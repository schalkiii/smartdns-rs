# CI 工作流与排查

本文说明仓库里各 GitHub Actions 工作流的职责、工具链 pin 和常见失败处理。
发布策略与不可回退的约束仍以 `AGENTS.md` 的「Release & Packaging」为准；本文只
补充日常操作和排查入口。

## 工作流一览

| 文件 | 触发 | 作用 |
| :--- | :--- | :--- |
| `test.yml` | push 到 `main`、`release/**`、`ci*`；PR 到 `main`、`release/**` | 三平台测试、cleanliness、跨目标 `cargo check` |
| `web-ui.yml` | push 到 `main` 且改动 `webui/**`、`src/**`、Cargo 清单或本工作流 | 前端 `npm test`/`npm run build`，再构建两个带内嵌前端的发行包 |
| `perf.yml` | 手动触发；PR/push 到 `main` 且改动 Rust 或性能脚本 | 构建 release，跑 `contrib/perf/run_perf_suite.py`，把摘要写进 job summary，PR 同仓库时更新置顶评论 |
| `nightly.yml` | 每天 03:30 UTC；push 到 `ci*`；手动触发 | 调用 `build.yml`，不构建 macOS，产物保留在 Actions |
| `nightly-macos.yml` | 每天 05:30 UTC；手动触发 | 单独验证两个 darwin 目标，避免 macOS runner 抽风拖红 nightly |
| `version.yml` | 手动触发，选择 major/minor/patch/rc/beta/alpha | 升版本、提交并打 tag，再调用 `build.yml` 发布 |
| `build.yml` | 被 `nightly.yml`/`version.yml` 调用，也可手动触发 | 矩阵编译、打包、聚合 release、推送 ghcr |
| `wfcleanup.yml` | 手动触发 | 按天数/保留数清理旧 workflow run，可勾选 `dry_run` 先预览 |

`test.yml` 的 `test` 矩阵只跑三个有代表性的目标：`x86_64-apple-darwin`
（`macos-15-intel`）、`x86_64-pc-windows-msvc`、`x86_64-unknown-linux-musl`。
`compatibility` 矩阵负责其余交叉目标，只做 `cargo check`，不跑运行时测试；
macOS 不放进 compatibility，避免一次 push 同时占用多个 macOS runner。

## 复用构建与发布

`build.yml` 是唯一负责发行资产的入口，内部按职责拆成四块：

| Job | 职责 |
| :--- | :--- |
| `build` | Windows/Linux/Android 矩阵，编译、打包、上传 artifact；不直接写 GitHub Release |
| `build-macos` | 两个 darwin 目标，固定在 `macos-15-intel`；由 `include_macos` 控制是否运行 |
| `release` | 等 `build` 和 `build-macos` 都成功后，下载全部 artifact，生成 `SHA256SUMS-<version>.txt`，一次性发布 |
| `build-docker` | 等完整产物集成功后，构建并推送多架构 ghcr 镜像 |

注意：

- 不要在 `build` 矩阵里加 `softprops/action-gh-release`。多个矩阵 job 并发写同一个
  tag 时 GitHub 会丢资产；发布只能放在单个 `release` job。
- `release` 要求 `build-macos` 成功，避免发出缺少 darwin 包的版本；nightly 把
  `include_macos` 设为 `false`，所以 `build-docker` 仍能运行。
- reusable workflow 的权限上限由调用方决定。`version.yml` 和 `nightly.yml` 必须
  同时给 `contents: write` 与 `packages: write`，否则会在启动阶段报
  `startup_failure`，日志里没有具体 job。
- `version.yml` 的 `publish`（crates.io）当前必然失败：`hickory-*` 等依赖是 git
  依赖，`cargo publish` 在 manifest 校验阶段就会拒绝。该步骤带
  `continue-on-error`，失败只留 warning；不要据此声称已经发布到 crates.io。

## 工具链 pin

- Rust 版本固定在 `.github/actions/setup/action.yml` 的 `rust_toolchain` 默认值，
  当前为 `1.100.0`。`dtolnay/rust-toolchain@stable` 只是 action 名，实际版本由
  `toolchain` 输入决定。
- 升 pin 时把新 lint 的修复放在同一个 PR：先改默认值，再跑
  `cargo +<version> fmt --check`、`cargo +<version> clippy --all-targets` 和全量
  测试；不要只改 pin 让 CI 先红。
- WebUI 固定在 Node 22。Node 20 不支持当前的 `--experimental-strip-types`，降级
  会让 `npm test` 直接失败。
- Action 版本按大版本跟随上游（如 `actions/checkout@v4`、
  `actions/upload-artifact@v5`）；升级前先看 breaking changes，不盲目改 SHA。

## 常见失败

### `startup_failure`，没有任何 job

调用 reusable workflow 的 job 权限低于 `build.yml` 的 workflow 级权限。检查
`version.yml`/`nightly.yml` 是否同时声明 `contents: write` 和 `packages: write`。
GitHub 不允许被调用 workflow 提升权限。

### macOS job 一直 queued，随后 cancelled

典型现象是 `runner_id=0`、`steps=0`，排队约 15 分钟后被取消。`continue-on-error`
只覆盖 failure，不覆盖 cancelled，所以这种 job 会把整轮 run 判红。处理方式：

- 测试只保留一个 macOS 目标，放在 `macos-15-intel`；
- 发版的 darwin 构建放 `build-macos`，nightly 的 darwin 放
  `nightly-macos.yml`；
- 不要把 macOS 重新塞回主矩阵，也不要加一个 `macos_optional` 之类的
  best-effort 输入，它救不了 cancelled。

### Release 缺资产

先看 `release` job 的下载 pattern 和 artifact 名是否一致。资产名由
`smartdns-<target>-<label>` 组成，`<label>` 来自 `.github/actions/sanitize-label`；
所有命名和下载 artifact 的 job 都要用同一份输入重算 label。若某个矩阵 job 绿了
但 release 缺包，优先怀疑是否有人在矩阵 job 里并发发布了同一个 tag。

### crates.io 步骤失败

`version.yml` 的 `publish` 失败是已知状态，不是发版阻塞项。确认日志里是
manifest 校验错误（git 依赖没有 crates.io 版本），而不是 token 或网络问题；
不要为了让它变绿去删依赖版本约束。

### WebUI 产物过期

CI 会重新构建前端并覆盖 `webui/out`，所以本地忘记重建在 CI 不一定暴露，但发布
的二进制可能仍嵌入旧 UI。改 `webui/src` 后本地必须执行：

```bash
cd webui
npm ci
npm test
npm run build
```

再把新的 `webui/out` 一起提交。入库前按 `AGENTS.md` 的 TSD 说明检查真实磁盘
字节，不要只信 Node 的读取结果。

### 性能评论没有出现

`perf.yml` 只在 PR 来自本仓库（非 fork）时更新评论；fork PR 仍会跑性能测试和
上传 artifact，但不会拿到写评论的 token。先看 job summary 和 `perf-results`
artifact，不要先怀疑性能脚本。

## 本地复现

没有 `just` 时用等价命令：

```bash
cargo fmt --check
cargo clippy --all-targets
cargo test --workspace
cd webui && npm test && npm run build
```

改 workflow 后至少做一次 YAML 解析：

```bash
python -c "import yaml, pathlib; [yaml.safe_load(p.read_text()) for p in pathlib.Path('.github/workflows').glob('*.yml')]"
```

## 修改 CI 的检查清单

- [ ] 新 job 的 `needs`、`if`、`permissions` 和 `concurrency` 是否明确；
- [ ] 是否会新增 macOS runner 占用；能否放到独立 workflow；
- [ ] 发布路径是否仍然只有一个 `release` job；
- [ ] artifact 名和 `sanitize-label` 调用是否同步；
- [ ] 是否更新了本文、`AGENTS.md` 和 `docs/TEST-MATRIX.md` 的相关描述；
- [ ] YAML 能解析，相关命令本地能跑通。
