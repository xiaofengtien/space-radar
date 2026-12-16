# 棱镜 · ModelPrism v3.3 Pro（Rust + Tauri v2 商用桌面端）

面向对外商用分发的原生桌面客户端，支持 **macOS (`.app` / `.dmg`)** 与 **Windows (`.exe` / `.msi`)**。

## 核心能力与商业加固

1. **商业授权门禁**（[src-tauri/src/license.rs](src-tauri/src/license.rs)）：
   - 直连 `https://auth.aaron2025.xyz`（`/api/activate` + `/api/recheck`），Crockford Base32 硬件机器码绑定（macOS `IOPlatformUUID` / Windows `MachineGuid + C: 卷标`）。
   - Rust 内核强拦截 + 本地缓存机器码一致性校验 + 5 分钟后台心跳重验（支持远程封禁收回）+ 24 小时断网离线宽限。
   - 后台建品配置：在 `https://auth.aaron2025.xyz/adming` 创建产品，产品标识填 `prism`（同时兼容 `modelprism` / `lingjing` / `prsm`），卡密前缀推荐 `PRSM-`。
2. **核心资产 100% 编译进 Rust 机器码**：
   - 价目表、模型冒充判定、8 题智能评测、8 级破甲探针、Token 虚标审计、SSE 流式 TTFT/TPS 测速、Tools/JSON Mode 能力矩阵与报告生成器均编入 Release LTO + 符号剥离的原生二进制。
   - 前端零内联 `onclick` 与严格 `script-src 'self'` CSP，Release 禁用 DevTools 并屏蔽右键审查与 F12。
3. **产品功能矩阵**：
   - **多站点方案管理（Profiles）**：保存多家中转站 URL / Key / 代理，一键切换并自动载入对应站点历史心跳曲线。
   - **连通监控卡片墙**：每模型独立卡片展示 **首字 TTFT (ms)**、**吐字速度 (tok/s)**、**端点 PING (ms)**、历史可用率与**近 60 次心跳柱状图**（本地持久化至 `~/.modelprism/heartbeat_history.json`），支持 30s / 60s / 5m 自动巡检且绝不清空深度评测表。
   - **高并发压测 / 多模型对比 / 5 阶段深度验真**：智能（8题+超时自动重试）→ 掺水 / 缓存命中 / 指纹 → 破甲 → 开发能力矩阵（Stream / Tools / JSON / 鹈鹕 SVG）→ 成本与 Token 虚标计费审计。
   - **一键导出**：带品牌水印的可视化暗色 HTML 验真报告（已脱敏不含 API Key）、UTF-8 BOM CSV 与完整 JSON。

## 本地开发与打包

```bash
cd src-tauri
cargo test          # 运行 8 项 Rust 核心单元测试
cargo tauri dev     # 开发预览
cargo tauri build   # 打包 Release LTO 原生安装包
```

## 双平台自动发版 (GitHub Actions)

已配置 `.github/workflows/release.yml`：推送仓库并打 Tag（如 `git tag v3.3.0 && git push --tags`）自动产出 **macOS Apple Silicon + Intel `.dmg`** 与 **Windows `.exe` / `.msi`** 安装包。
