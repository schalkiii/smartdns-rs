#Requires -Version 7.0
<#
.SYNOPSIS
    在独立端口上跑 smartdns 的持续/过载 UDP 压测，并检查内存、丢包和压测后可用性。

.DESCRIPTION
    只操作本脚本启动的临时 smartdns 进程，不会碰 9053 生产端口。
    压测期间每 0.5 秒采样一次工作集/私有内存和进程 CPU；结束后再做一次
    真实 DNS 查询，确认服务没有被打死。结果写入 soak-result.json。

.EXAMPLE
    pwsh -File contrib/perf/soak_udp.ps1 -Seconds 60 -Clients 64 -Inflight 16
    pwsh -File contrib/perf/soak_udp.ps1 -Seconds 30 -Clients 128 -Inflight 64
#>
[CmdletBinding()]
param(
    [string]$Exe = 'Z:\rust_target\samrtdns-rs\release\smartdns.exe',
    [string]$Config = 'Z:\rust_target\bench\static.conf',
    [string]$LoadExe = 'Z:\rust_target\bench\udp_load_inflight.exe',
    [string]$Domain = 'perf.test',
    [int]$Port = 15360,
    [int]$Clients = 64,
    [int]$Inflight = 16,
    [int]$Seconds = 60,
    [int]$WarmupSeconds = 1,
    [int]$MaxMemoryGrowthMB = 64,
    [string]$OutputDir = 'Z:\rust_target\bench\soak'
)

$ErrorActionPreference = 'Stop'

if ($Port -eq 9053) {
    throw '拒绝在 9053 生产端口上跑压测；请换一个独立端口。'
}
foreach ($path in @($Exe, $Config, $LoadExe)) {
    if (-not (Test-Path -LiteralPath $path)) {
        throw "找不到文件：$path"
    }
}
if ($Seconds -lt 5) {
    throw 'Seconds 至少 5 秒。'
}

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
$serverOut = Join-Path $OutputDir 'server.out.log'
$serverErr = Join-Path $OutputDir 'server.err.log'
$loadOut = Join-Path $OutputDir 'load.out.log'
$loadErr = Join-Path $OutputDir 'load.err.log'
$resultPath = Join-Path $OutputDir 'soak-result.json'

$existing = Get-NetUDPEndpoint -LocalPort $Port -ErrorAction SilentlyContinue
if ($existing) {
    throw "端口 $Port 已被进程 $($existing.OwningProcess) 占用，先停掉再跑。"
}

$server = $null
$load = $null
$samples = [System.Collections.Generic.List[object]]::new()
$failure = $null
$lookupText = ''

try {
    $server = Start-Process -FilePath $Exe `
        -ArgumentList @('-c', $Config) `
        -WorkingDirectory (Split-Path -Parent $Config) `
        -RedirectStandardOutput $serverOut `
        -RedirectStandardError $serverErr `
        -PassThru

    $deadline = (Get-Date).AddSeconds(10)
    $endpoint = $null
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 200
        $endpoint = Get-NetUDPEndpoint -LocalPort $Port -ErrorAction SilentlyContinue
        if ($endpoint) { break }
        if ($server.HasExited) {
            throw "smartdns 启动后退出了，查看 $serverErr"
        }
    }
    if (-not $endpoint) {
        throw "smartdns 没有在 10 秒内监听 $Port"
    }

    $server.Refresh()
    $startCpu = $server.TotalProcessorTime.TotalSeconds
    $startWorkingSet = $server.WorkingSet64

    $loadArgs = @(
        '--server', "127.0.0.1:$Port",
        '--clients', "$Clients",
        '--inflight', "$Inflight",
        '--seconds', "$Seconds",
        '--warmup', "$WarmupSeconds",
        '--name', $Domain
    )
    $load = Start-Process -FilePath $LoadExe `
        -ArgumentList $loadArgs `
        -RedirectStandardOutput $loadOut `
        -RedirectStandardError $loadErr `
        -PassThru

    while (-not $load.HasExited) {
        Start-Sleep -Milliseconds 500
        try {
            $server.Refresh()
            $samples.Add([pscustomobject]@{
                at       = (Get-Date).ToString('o')
                working  = [int64]$server.WorkingSet64
                private  = [int64]$server.PrivateMemorySize64
                cpu_sec  = [double]$server.TotalProcessorTime.TotalSeconds
            })
        } catch {
            break
        }
    }
    $load.WaitForExit()

    Start-Sleep -Seconds 2
    $server.Refresh()
    $endCpu = $server.TotalProcessorTime.TotalSeconds
    $endWorkingSet = $server.WorkingSet64
    $endPrivate = $server.PrivateMemorySize64
    $samples.Add([pscustomobject]@{
        at      = (Get-Date).ToString('o')
        working = [int64]$endWorkingSet
        private = [int64]$endPrivate
        cpu_sec = [double]$endCpu
    })

    $loadText = ''
    if (Test-Path -LiteralPath $loadOut) {
        $loadText = [string](Get-Content -LiteralPath $loadOut -Raw)
    }
    $loadErrorText = ''
    if (Test-Path -LiteralPath $loadErr) {
        $loadErrorText = [string](Get-Content -LiteralPath $loadErr -Raw)
    }

    $qps = 0
    $sent = 0
    $ok = 0
    $failed = 0
    $lossPct = [double]::NaN
    if ($loadText -match 'qps=(\d+)') { $qps = [int]$Matches[1] }
    if ($loadText -match 'sent=(\d+)') { $sent = [int]$Matches[1] }
    if ($loadText -match 'ok=(\d+)') { $ok = [int]$Matches[1] }
    if ($loadText -match 'failed=(\d+)') { $failed = [int]$Matches[1] }
    if ($loadText -match 'loss_pct=([0-9.]+)') {
        $lossPct = [double]::Parse($Matches[1], [System.Globalization.CultureInfo]::InvariantCulture)
    }

    # Windows 自带 nslookup 不能可靠指定端口，这里复用压测器的正向应答校验：
    # 1 个客户端、1 个在途、1 秒，只有收到 QR=1、RCODE=0、ANCOUNT>0 的应答才算 ok。
    $probeText = (& $LoadExe --server "127.0.0.1:$Port" --clients 1 --inflight 1 `
            --seconds 1 --warmup 0 --timeout-ms 300 --name $Domain 2>&1 | Out-String)
    $probeOk = 0
    if ($probeText -match 'ok=(\d+)') { $probeOk = [int]$Matches[1] }
    $lookupOk = $probeOk -gt 0
    $lookupText = $probeText.Trim()
    $endpointAfter = Get-NetUDPEndpoint -LocalPort $Port -ErrorAction SilentlyContinue

    $maxWorkingSet = ($samples | Measure-Object -Property working -Maximum).Maximum
    $maxPrivate = ($samples | Measure-Object -Property private -Maximum).Maximum
    $memoryGrowthMB = [math]::Round(($maxWorkingSet - $startWorkingSet) / 1MB, 2)
    $cpuSeconds = [math]::Round($endCpu - $startCpu, 2)
    $cpuPerQueryUs = if ($sent -gt 0) {
        [math]::Round(($endCpu - $startCpu) / $sent * 1000000, 2)
    } else { 0 }

    $checks = [ordered]@{
        load_exit_zero   = ($load.ExitCode -eq 0)
        no_failed        = ($failed -eq 0)
        no_loss          = ([double]::IsNaN($lossPct) -or $lossPct -eq 0)
        memory_bounded   = ($memoryGrowthMB -le $MaxMemoryGrowthMB)
        port_still_open  = [bool]$endpointAfter
        dns_still_answers = [bool]$lookupOk
    }
    $passed = -not ($checks.Values -contains $false)

    $result = [ordered]@{}
    $result.timestamp = (Get-Date).ToString('o')
    $result.passed = $passed
    $result.exe = $Exe
    $result.config = $Config
    $result.port = $Port
    $result.clients = $Clients
    $result.inflight = $Inflight
    $result.seconds = $Seconds
    $result.qps = $qps
    $result.sent = $sent
    $result.ok = $ok
    $result.failed = $failed
    $result.loss_pct = $lossPct
    $result.cpu_seconds = $cpuSeconds
    $result.cpu_us_per_query = $cpuPerQueryUs
    $result.start_working_mb = [math]::Round($startWorkingSet / 1MB, 2)
    $result.max_working_mb = [math]::Round($maxWorkingSet / 1MB, 2)
    $result.end_working_mb = [math]::Round($endWorkingSet / 1MB, 2)
    $result.working_growth_mb = $memoryGrowthMB
    $result.max_private_mb = [math]::Round($maxPrivate / 1MB, 2)
    $result.checks = $checks
    $result.load_output = "$loadText".Trim()
    $result.load_error = "$loadErrorText".Trim()
    $result.dns_lookup_ok = [bool]$lookupOk
    $result.probe_output = $lookupText
    $result | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $resultPath -Encoding utf8

    Write-Output ("soak: qps={0} sent={1} failed={2} loss={3}% cpu={4}s cpu/query={5}us mem={6}MB->{7}MB growth={8}MB" -f `
        $qps, $sent, $failed, $lossPct, $cpuSeconds, $cpuPerQueryUs, `
        $result.start_working_mb, $result.max_working_mb, $memoryGrowthMB)
    Write-Output ("checks: " + (($checks.GetEnumerator() | ForEach-Object { "{0}={1}" -f $_.Key, $_.Value }) -join ' '))
    Write-Output "result: $resultPath"

    if (-not $passed) {
        $failure = '压测验收未通过，见 soak-result.json'
    }
}
catch {
    $failure = "$($_.Exception.Message) at $($_.ScriptStackTrace) line=[$($_.InvocationInfo.Line.Trim())] offset=$($_.InvocationInfo.OffsetInLine)"
    try {
        $result = [ordered]@{
            timestamp = (Get-Date).ToString('o')
            passed    = $false
            error     = $failure
            port      = $Port
            clients   = $Clients
            inflight  = $Inflight
            seconds   = $Seconds
        }
        $result | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $resultPath -Encoding utf8
    } catch { }
}
finally {
    if ($load -and -not $load.HasExited) {
        Stop-Process -Id $load.Id -Force -ErrorAction SilentlyContinue
    }
    if ($server -and -not $server.HasExited) {
        Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
    }
}

if ($failure) {
    Write-Error $failure
    exit 1
}
exit 0
