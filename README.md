# DeskWords

<img src="crates/app/assets/DeskWords-icon.png" alt="DeskWords 图标" width="96" align="right" />

Windows 11 桌面常驻背单词卡片。Rust + Win32 GDI 自绘，绿色便携；只读内容库 + 本地 SQLite 进度库，以「环境触发式微学习」为定位：回到桌面时扫一眼卡片，按需单击展开深潜，不打断工作流。

图标为深蓝底、奶油白衬线 `A` 与暖铜下划线，四角透明；由 `scripts/make_icon.ps1`（GDI+ 预缩放 + `scripts/make_icon.py` 圆角 alpha）从 2048 px 母版生成 10 档 ICO，构建时经 `crates/app/build.rs` 以 Windows SDK `rc.exe` 嵌入 `DeskWords.exe`（含产品名与版本信息）。

## 核心特性

- **零打扰常驻**：不置顶、可拖动、可调透明度（下限 70）；全屏应用运行时通过 `SHQueryUserNotificationState` 暂停显示与预取，不弹通知、无模态弹窗；单实例运行（`DeskWordsSingleInstance` 互斥锁）。
- **单击切换两态**：卡片范围内原地单击切换收起 ↔ 展开（`Esc` 收起），位移超过 2 px 走拖拽；禁用文本选中与复制。展开/收起采用临界阻尼弹簧（可中途反向并保留速度、窗口高度无过冲），释义行逐行渐显而非半程硬切；词头与释义在双态保持同一位置，展开仅向下追加详情，底部工具行（进度、连续天数、统计/设置）与作答按钮按序分层显现，减少切换时的跳跃感。
- **固定宽度、动态高度**：主卡片固定 600 逻辑 px，适配 150% DPI（Per-Monitor DPI Awareness V2）；词条字号按实测词长在 70→46 间降级以单行容纳长词；收起态高度 `204 + 36 × min(释义行数, 5)`，展开态按实际内容顺延并钳制在卡片所在显示器工作区可用高度（−24 px）内。
- **三态作答与 SM-2**：`不认识 / 模糊 / 认识` 等宽底栏，驱动间隔重复调度与当日会话队列重排；调度与队列逻辑位于独立的 `deskwords-core` crate，跨平台可测。一次作答的学习状态与作答事件在同一事务提交，写入失败时保留当前卡片、不推进队列。
- **发音**：音标旁唯一内联发音按钮（4× 超采样抗锯齿，140 ms 按压反馈）。发音链路为「本地磁盘缓存 → 有道 dictvoice 真人发音（美音/英音可切）→ Windows SAPI 兜底」，全屏或接口不可用时静默降级；只接受完整下载的合法音频，确认损坏的缓存文件会被删除后重下。
- **对话框与统计**：展开态底部工具行左侧为「进度 done / limit」与连续天数、右侧为统计/设置图标（36×36 热区）；设置与统计对话框宽 540 逻辑 px，取词 380，从备份恢复 460，均不透明，锚定主卡片居中并限制在卡片所在屏幕工作区范围内。统计面板含今日完成、待复习量、连续天数、正确率与遗忘曲线。
- **设置立即生效**：词书选择、每日新词额度等设置在同一事务内保存；保存成功后对当日会话队列做对账——只剔除不再允许的新词、补入新允许的词，保留已有卡片（含当日回炉卡）的排位与单日巩固记录；保存失败则整体回滚并保留设置窗口提示错误。
- **内容与进度分离**：只读词库 `data/content.db`（ECDICT 派生，随包分发、带 `content_id/content_version`）与可写进度库 `data/deskwords.db` 分离；学习状态以拼写为键，词库重建不会让进度错位。生词本与设置属于进度库；旧版单库首次启动自动拆分并保留 `deskwords.legacy.db`。
- **数据备份与恢复**：备份只含进度库（不再携带数 MB 词库），先写 `.part` 临时文件并校验后才发布为 `.db`；恢复按「校验备份（旧版整库备份会按当前内容库自动转换为进度）→ 生成并校验恢复前快照 → 写入临时文件并校验 → 关闭连接 → 原子替换 → 重开校验」执行，校验含 SQLite 完整性、外键完整性、schema 版本、必要表列与 `content_id`，任何一步失败都不会覆盖当前数据，失败时保留恢复窗口并提示原因；重开失败时用快照副本回滚并复验，只有回滚后数据库可用才报告已回滚；恢复成功后重建当日队列。
- **取词**：`Ctrl+Alt+C` 模拟 `Ctrl+C` 取得当前选中词并查词加入生词本；该操作会覆盖系统剪贴板且不恢复（见 ADR-004 决策）。取词在后台线程等待剪贴板，不阻塞卡片交互。

### 网络边界

唯一外部主机为 `dict.youdao.com`，仅用于按需下载单词发音音频（缓存于 `data/audio/{us|uk}/`）。不上传用户数据、不含账号与遥测；离线环境下自动回退系统 SAPI。

### 快捷键

默认 `Ctrl+Alt` 组合：`U` 不认识、`K` 认识、`F` 模糊、`C` 取词、`Q` 退出；可在设置中切换为裸 `F6–F10` 方案以避开冲突（仅保留这两套方案；旧 `Ctrl+Alt+Shift` 已下线，历史设置值自动回落默认方案）。

### 资源红线

空闲工作集 ≤ 40 MB（目标 30 MB）、空闲 CPU ≤ 0.3%、启动 ≤ 1.5 s；实机空闲工作集约 16–20 MB。不引入 GUI 框架、WebView、异步运行时或网络库。

## 技术架构

纯 Rust + Win32 API + GDI 双缓冲自绘，无运行时外部 GUI 依赖；工作区为四个 crate：

| Crate | 职责 |
|---|---|
| `crates/core` | 纯逻辑：SM-2 调度、当日队列生成；无平台依赖，含单元测试 |
| `crates/store` | 本地存储：只读内容库 + 可写进度库、迁移/备份校验、队列与统计查询 |
| `crates/importer` | 构建期工具：ECDICT CSV 与 Tatoeba 句对 → 内容数据库（不随产品运行） |
| `crates/app` | Windows 外壳：分层窗口、DPI 与 GDI 绘制、热键、取词、音频播放 |

内容库由构建期工具从原始数据源生成；原始词库数据、运行时数据库与用户学习记录均不随本仓库分发。

### 数据布局

```
data/
  content.db     只读词库（随包分发，带 content_id / content_version；请勿修改）
  deskwords.db   进度库（设置、学习状态、作答事件、生词本；备份主体）
  deskwords.legacy.db  旧版单库拆分时保留的原库（手动兜底，不参与恢复列表）
  backups/       进度库备份（*.db）
  audio/         按需缓存的发音音频
```

## 构建与验证

需要 Windows 11 x64 与 Rust 工具链：

```powershell
cargo build --release --workspace
powershell -ExecutionPolicy Bypass -File .\scripts\verify.ps1
.\target\release\DeskWords.exe
```

`verify.ps1` 依次执行 `cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 与 release 构建。release 通过 `.cargo/config.toml` 静态链接 CRT，便携版不依赖 VC++ 运行库；`scripts/check_pe.py` 同时校验 GUI 子系统与“仅导入 Windows 系统 DLL”。

## 许可与署名

代码采用 [MIT License](LICENSE)。内置数据来源与署名要求见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)：

- ECDICT 词库与词根（MIT）
- Tatoeba 例句（CC BY 2.0 FR）
- 有道词典真人发音（按需缓存与播放，不随应用分发音频文件）
- Windows SAPI（系统组件）

分发本应用时须保留 `THIRD_PARTY_NOTICES.md`。
