# TO-DO LIST

本文件只保留仍未完成的缺口。已完成的配置指令不再逐条罗列；逐项覆盖与写法
见 `docs/port-gap-analysis.md`，当前审计待办见
`docs/AUDIT-REPORT-2026-12-02.md`。已完成功能不保证没有边界问题，改动后仍以
测试和运行态为准。

## 服务管理器

- [x] systemd / sysvinit / OpenRC（Linux）、launchctl（macOS）、sc（Windows）
- [x] Procd（OpenWrt）；由 OpenWrt 的 initd 脚本使用 procd

## 配置指令

- [ ] `bind-cert-key-pass`

  目前只解析该键，加载私钥时不会用它解密。加密私钥请先解密成明文 PEM，
  再配 `bind-cert-key`；不要把「能解析」当成「已支持」。

## 测试与文档（来自 2026-12-02 审计）

- [x] T-3：WebUI 测试（node:test 覆盖 `format.ts`、`chart.ts`、`api.ts`、
  `dashboard-forms.ts` 共 22 例；组件提交/统计逻辑已覆盖，CI 已跑 `npm test`）
- [x] T-4：`Installer` 7 例、Windows 服务定义 1 例、Linux 服务模板快照 4 例；
  Linux 已用 WSL 全量 check/clippy/test 验证
- [ ] A-2：查询日志惰性收集（会改变「打开面板即可看最近查询」的语义，
  需先确认产品行为）
- [x] D-6：补 `docs/CI.md`（job 拓扑、工具链 pin 升级、nightly 排查）

T-5 已完成，见 `tests/e2e_dns_test.rs`；其余已修项不再回填到本文件。
