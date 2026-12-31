# svnui

中文 | [English](README_EN.md)

一个受 [gitui](https://github.com/gitui-org/gitui) 启发的 SVN (Subversion) 终端 UI 客户端，使用 Rust + [ratatui](https://github.com/ratatui/ratatui) 编写。

## 架构图

由 [Archify](https://github.com/tt-a1i/archify) 依据源码生成的交互式运行时架构图（编辑风格浅色主题，可切换暗色、路径追踪、引导视图）：

[![svnui 运行时架构](docs/architecture/svnui-architecture.png)](https://htmlpreview.github.io/?https://github.com/LiuYinCarl/svnui/blob/master/docs/architecture/svnui-architecture.html)

点击图片可在线查看交互式版本；图的源规格为 [docs/architecture/svnui.architecture.json](docs/architecture/svnui.architecture.json)（校验规格变化可对比架构演进）。

## 功能预览（截图与操作录屏）

演示数据为公开的 [spdlog](https://github.com/gabime/spdlog) 提交历史（经 git2svn 转换为 SVN 仓库），
录制管线为 asciinema + agg，一条命令可重复生成全部素材：`scripts/record_demos.sh`。

| 状态页：目录树 / 暂存提交集 / 路径过滤 | 提交：提交集 + 信息输入 + 确认 |
| --- | --- |
| ![状态页](docs/screenshots/status.gif) | ![提交](docs/screenshots/commit.gif) |

| 日志页：修订 diff / 标记区间 diff / 全历史搜索 | 文件查找 → 文件历史 → Blame → 弹窗内搜索 |
| --- | --- |
| ![日志页](docs/screenshots/log.gif) | ![Blame](docs/screenshots/blame.gif) |

| 补丁管理：保存 / 预览 / 还原 / 应用 | 帮助弹窗（`?`） |
| --- | --- |
| ![补丁](docs/screenshots/patches.gif) | ![帮助](docs/screenshots/help.png) |

| 仓库概览（`i`） | |
| --- | --- |
| ![仓库概览](docs/screenshots/info.png) | |

| .svnignore：隐藏过滤 + 编辑器实时语法检查 | 非法规则行内报错（保存前拦截） |
| --- | --- |
| ![.svnignore](docs/screenshots/svnignore.gif) | ![.svnignore 语法检查](docs/screenshots/svnignore.png) |

## 功能

覆盖日常最常用的 SVN 操作：

| 功能 | 说明 |
| --- | --- |
| **状态视图** | `svn status` 结果按目录树展示，M/A/D/C/? 状态彩色标识；locked（`K`）、switched（`S`）、copied（`+`）也有徽标，仅切换/仅加锁的条目不会再被丢弃，目录可折叠/展开；未版本化（`?`）目录也能展开——子项按需从磁盘读取（遵守 `.svnignore`），可以浏览并只暂存其中的某个文件（`svn add --parents` 自动补上缺失的父目录）；`f` 切换平铺视图（只列 M/A/D 文件，目录缩写、超长时中间省略） |
| **分支信息** | 状态栏常驻显示当前分支，提交确认弹窗显示目的分支与将提交的文件列表 |
| **Diff 面板** | 选中文件自动显示 `svn diff`，带行号与 +/− 高亮；tab 展开为空格（不画箭头，同 GitHub 渲染）；纯空白改动用**底色**标出差异区间——删除侧暗红、新增侧暗绿，区间内的 tab 单元格再用中性灰区分（不借助 `·` 等可见字符表示空白）；`w` 只显示纯空白改动（保留文件名与 hunk 头，切换时保持当前浏览位置）；`f` 查看整个文件——待提交的 diff 显示工作副本内容，历史 diff 显示**该修订时**的文件（多文件 diff 取光标所在的 `Index:` 段，补丁预览无对应文件），且是**全上下文 diff**：文件所有行都在，新增行绿色、被删行按原位置插入为红色；未版本化文件直接显示内容 |
| **暂存/提交** | `space` 暂存（加入提交集），`A` 全部暂存，`U` 全部取消；提交集中的文件/目录在树中**名字前显示绿色 `*`**（整棵子树都已暂存的目录同样标记），未暂存的行不带标记；暂存未版本化文件会自动 `svn add`，暂存已从磁盘删除的文件/目录会自动 `svn rm` 调度删除；提交集为空时拒绝提交。取消暂存只从提交集移除路径，已经执行的 `svn add` 仍保留在 SVN 里；要撤销 add，对 `A` 路径再按 `a`（或 `r`）走 `svn revert`（确认后执行：普通新文件仍留在磁盘上、只是不再纳入版本控制）。输入框支持中文/宽字符与多行粘贴，`Tab` 回填最近提交信息（自己的提交排序在前、亮色加粗，他人的置灰，行首固定 10 列显示作者，回填只插入消息文本） |
| **日志视图** | `svn log -v` 修订列表 + 变更路径与提交信息详情，滚动到底部自动加载更早的修订（分页，每次 50 条）；`m` 切换“我的提交”（扫描当前分支最近 200 个修订并筛出当前用户，后台异步预取更早的 20 条自己的提交，滚动到底部时展示并继续预取）；`/` 弹出搜索框（输入时实时筛选当前列表，回车用 `svn log --search` 搜索全部历史，同样支持滚动分页）；`space` 标记多个修订后 `d`/`Enter` 查看合并 diff；`p` 选择该修订里的变更路径，直接看该文件在该修订的 diff |
| **文件历史** | `t` 查看选中文件/目录的 `svn log` 历史，弹窗内 `Enter` 直接看该修订 diff，`b` 查看该文件 Blame，`c` 切换 `--stop-on-copy`（从分支/复制点开始，不追溯源分支旧历史）；滚动到底部自动加载更早的修订（分页，每次 50 条），标题实时显示已加载条数，到达首个修订后停止 |
| **文件搜索** | `Ctrl+p` fzf 式模糊搜索文件，命中字符高亮，回车跳转到该文件的历史，`Ctrl+b` 查看该文件 Blame |
| **Blame** | `svn blame` 按修订号着色显示（状态树 `b`、文件历史弹窗 `b`、文件搜索 `Ctrl+b`）；弹窗内 `j/k` 移动光标行，`Enter` 查看该行修订的 diff |
| **还原** | `svn revert` 选中文件；提交集非空时还原整个提交集（带确认） |
| **更新** | `u` 先执行 `svn status -u` 显示远端变更（可滚动的预览：将要更新哪些文件、本地改动、落后修订数），确认后才执行 `svn update`；日志页 `o` 更新到指定修订。两者均带确认 |
| **切换分支** | `s` 打开分支选择弹窗：异步列出仓库里的切换目标（`^/trunk`、`^/branches/*`、`^/tags/*`，来自 `svn list`），也可直接输入任意 URL 或 `^/path`；`↑/↓` 从列表挑选，`Enter` 确认后执行 `svn switch`（保留本地修改，冲突延后处理），完成后自动刷新状态与分支信息 |
| **冲突查看** | `x` 查看选中冲突路径的详情（文本/属性/树冲突、涉及属性、左右源修订）；**不执行** `svn resolve`，请在编辑器/合并工具中解决后用 svn 处理 |
| **清理工作副本** | `C` 执行 `svn cleanup`（带确认，并提示确认没有其他 SVN 客户端在写）：清除中断操作遗留的写锁，修复 E155004/E155037 锁死状态；清理目标是工作副本根，从子目录启动也能修好整个工作副本，成功后刷新状态。svn 报 E155004/E155037 时错误弹窗会提示按 `C`（全局键，任意标签页可用） |
| **补丁管理** | `P` 将工作副本改动保存为带时间戳的补丁文件（`svn diff` 快照，不回滚工作副本）；`3` 打开补丁页浏览（最新在前）、`Enter`/`p` 预览（复用 Diff 弹窗）、`a` 应用（`svn patch`，带确认）、`d` 删除（带确认）。存储目录为平台数据目录，可用环境变量 `SVNUI_PATCH_DIR` 覆盖 |
| **过滤** | `/` 按路径过滤文件（状态页，弹窗输入，实时筛选；Esc 清除已有筛选）/ 搜索提交（日志页）。另外支持在工作副本根目录放 `.svnignore`（.gitignore 语法），命中的文件/目录不进入状态树，生效时状态页标题显示 `[N hidden by .svnignore]` 提示；`4` 打开内置编辑器（实时语法检查，`Ctrl+s` 保存并立即生效） |
| **仓库浏览（只读）** | `5` 打开只读仓库浏览器：懒加载 `^/` 下的 trunk/branches/tags 目录，`Enter`/`l` 展开目录或预览文件（`svn cat`），`t` 查看该路径的 `svn log`；只做 list/cat/log，不提供 copy/delete/mkdir/switch 等写操作 |
| **仓库信息** | `i` 全局快捷键打开仓库概览弹窗：svnui 与 svn 客户端版本、工作副本信息（路径/URL/分支/修订/最后变更）、远端 HEAD 对比（落后多少修订、最后一次提交）、当前改动统计（按状态分类计数 + 提交集大小） |
| **帮助** | `?` 查看全部快捷键；`Ctrl+h` 弹出 which-key 面板，按当前上下文（标签页／焦点窗格／弹窗）与状态列出可用快捷键（明显不可用项自动隐藏），任意其他键隐藏面板并照常执行 |
| **异步执行** | 所有 svn 命令在后台线程执行，UI 不卡顿，带 spinner/操作名/耗时；状态栏显示正在运行的 `svn update/commit/...` |

## 安装与运行

```bash
# 需要 Rust 工具链和 svn 客户端（>= 1.8；启动时会异步检查版本，过旧会弹警告）
cargo build --release

# 可选：诊断日志（记录 svn 子命令、耗时和错误；不含提交信息/密码）
svnui --log-file /tmp/svnui.log

# 在 SVN 工作副本中运行
svnui
# 或指定工作副本内的目录；svnui 会切换到工作副本根目录
svnui /path/to/working-copy/subdir
```

## 快捷键

| 按键 | 功能 |
| --- | --- |
| `q` / `Ctrl+C` | 退出（工作副本变更操作执行中会暂缓） |
| `j` / `↓` / `k` / `↑` | 移动选择 |
| `h` / `←` / `l` / `→` | 折叠 / 展开目录（未版本化目录按需从磁盘读取子项，可单独暂存里面的文件） |
| `g` / `G` | 跳到第一项 / 最后一项 |
| `PgUp` / `PgDn` | 翻页 |
| `space` | 暂存 / 取消暂存（切换提交集） |
| `A` / `U` | 全部暂存 / 全部取消暂存 |
| `a` | `svn add` 选中的未版本化文件；选区没有可加的 `?` 文件时，对已调度新增（`A`）的路径撤销 add（`svn revert`，确认后执行） |
| `r` | `svn revert` 选中的文件（`A` 路径只取消 add 调度，不恢复旧版本）；提交集非空时还原整个提交集（确认后执行） |
| `x` | 查看冲突详情（只读；不执行 `svn resolve`） |
| `c` | 聚焦提交信息输入框 |
| `Enter` | 提交（输入框内） |
| `Tab` | 提交输入框内：列出最近提交信息（自己的在前，他人置灰，行首固定 10 列显示作者），选中回填消息 |
| `u` | 先预览远端变更（`svn status -u`），确认后 `svn update` |
| `s` | 切换工作副本到其他分支/标签（`svn switch`，状态页） |
| `C` | 清理工作副本（`svn cleanup`：清除中断操作留下的写锁，全局快捷键） |
| `Ctrl+x` | 取消正在运行的 `svn update` / `svn switch` / `svn cleanup`（带确认；commit 不允许取消） |
| `d` | 全屏 Diff |
| `f` | 平铺视图：只显示 M/A/D 文件，目录名缩写（`a/b/c/file`），超长时省略中间路径；再按恢复树形 |
| `b` | Blame 文件（状态页 / 文件历史弹窗） |
| `t` | 查看选中文件/目录的提交历史 |
| `Ctrl+p` | 模糊搜索文件（回车查看文件历史） |
| `Ctrl+b` | 文件搜索弹窗：Blame 高亮的文件 |
| `/` | 过滤文件（状态页，弹窗输入，实时筛选）/ 搜索提交（日志页，弹窗输入，回车搜索全部历史）/ Diff、Blame 弹窗内增量搜索文本（实时高亮并滚动到匹配） |
| `n` / `N` | Diff、Blame 弹窗搜索：下一个 / 上一个匹配（循环） |
| `Enter` | Blame 弹窗：查看光标行所属修订的 diff |
| `h` / `l` | Diff、Blame 视图：左右滚动查看过长的行（窄终端） |
| `[` / `]` | Diff 视图：跳转到上一个 / 下一个文件的 diff 段（多文件 diff 时） |
| `w` | Diff 视图：只看纯空白改动（保留当前位置；再按恢复全部） |
| `f` | Diff 视图：查看整个文件（待提交 = 工作副本；历史 = 该修订版本；再按返回 diff） |
| `i` | 查看仓库概览（本地信息 + 远端 HEAD 对比 + 改动统计） |
| `F5` / `R` | 刷新状态 / 日志 / 补丁列表 / 重新加载打开的 diff 弹窗 |
| `P` | 保存工作副本改动为补丁文件（快照，不回滚） |
| `Tab` / `Shift+Tab` | 页内切换面板焦点（状态页：树/Diff/提交框；日志页：列表/详情）；提交输入框内 `Tab` 打开最近提交信息选择器。跨标签页用 `1`-`5` |
| `p` | 日志页：选择该修订的变更路径，查看该文件在该修订的 diff |
| `m` | 日志页：只看当前用户的提交（最近 200 个修订，更早的自己的提交后台每批预取 20 条；再按恢复全部） |
| `c` | 文件历史弹窗：切换 `--stop-on-copy` |
| `5` | 只读仓库浏览（branches/tags/文件）标签页 |
| `1` / `2` / `3` / `4` / `5` | 状态 / 日志 / 补丁 / `.svnignore` 编辑 / 仓库浏览 标签页 |
| `Enter` / `d` | 日志页：查看所选（或标记的多个）修订的 diff |
| `space` | 日志页：标记 / 取消标记修订 |
| `o` | 日志页：更新到所选修订 |
| `v` | 日志页：查看完整提交信息 |
| `Enter` / `p` | 补丁页：预览补丁（Diff 视图） |
| `a` | 补丁页：应用补丁（`svn patch`，确认后执行） |
| `d` | 补丁页：删除补丁文件（确认后执行） |
| `Ctrl+h` | 切换 which-key 快捷键面板（底部弹出，按当前上下文与状态显示可用操作，明显不可用的项自动隐藏；任意其他键隐藏面板并照常执行）。注意：终端需让 Backspace 发送 `0x7F`（Ctrl+h 为 `0x08`）；在 `.svnignore` 编辑器中 `Ctrl+h` 也用于开关面板，退格请用 Backspace |
| `?` | 帮助 |
| `Esc` | 关闭弹窗 / 取消 / 清除状态页文件筛选（搜索状态下：先取消输入或清除高亮，再次按下才关闭弹窗） |

## CI/CD

[![CI](https://github.com/LiuYinCarl/svnui/actions/workflows/ci.yml/badge.svg)](https://github.com/LiuYinCarl/svnui/actions/workflows/ci.yml)
[![Release](https://github.com/LiuYinCarl/svnui/actions/workflows/bump.yml/badge.svg)](https://github.com/LiuYinCarl/svnui/actions/workflows/bump.yml)

`.github/workflows/` 包含四条流水线：

- **ci.yml** — push / PR 时运行：fmt、clippy（零警告门禁）、**cargo-deny 依赖审计**（RUSTSEC 漏洞、许可证白名单、依赖来源与重复版本，策略在 `deny.toml`）、Linux/macOS 全量测试、覆盖率门禁（≥ 80%）、三平台 release 构建、压测（matrix 并行跑 13 个不同语言的流行开源仓库——redis / tmux(C)、clap(Rust)、slugify(JS)、ts-node(TS)、requests(Python)、gin(Go)、nlohmann/json(C++)、gson(Java)、jekyll(Ruby)、composer(PHP)、elixir(Elixir)、ohmyzsh(Shell)——各浅克隆 500 个提交后用 git2svn 转成 SVN，无头驱动 App 跑 60 轮随机操作，单 job 限时 15 分钟；日志记录源仓库 commit 以便复现）。
- **bump.yml** — 每次 push 到 master/main 自动运行：将 `Cargo.toml` 的补丁版本号 +1，提交（消息带 `[skip ci]`，避免触发自身流水线）、打 `vX.Y.Z` 标签并推送，随后调用 release.yml 完成发布。同一分支的多次 push 会串行排队执行，排队中的任务开始时先同步分支最新提交，避免算出过期版本号。
- **release.yml** — 推送 `v*` 标签时运行（也供 bump.yml 调用）：校验标签与 `Cargo.toml` 版本一致，在 Linux (x86_64)、macOS (arm64)、Windows (x86_64) 上构建 release 二进制并创建 GitHub Release。
- **reconcile.yml** — 每次 push 到 master/main 时及手动触发：读取 `Cargo.toml` 的版本号，若缺少 `vX.Y.Z` 标签则补打标签，若缺少对应 GitHub Release 则补发；已发布时什么都不做。与 bump.yml 共用 concurrency 组，避免重复创建同一标签。

### 发布新版本

日常向 master/main push 即可：bump.yml 会自动 bump 补丁版本并发布，无需手动操作。
**不要**手动提交带 `[skip ci]` 的版本号变更并和代码改动一起推送——GitHub 会跳过该次 push 的所有工作流（包括 bump.yml 和 reconcile.yml），导致不 bump、不打标签、不发布。

想发 minor / major 版本：push 前自己把 `Cargo.toml` 的 `version` 改成目标版本即可（bump 只会在其基础上再 +1 补丁位）。也可以手动打标签（标签 `vX.Y.Z` 必须与 `Cargo.toml` 版本一致）：

```bash
git tag v0.2.0
git push origin v0.2.0
```

如果标签指向的提交信息带 `[skip ci]`（如自动 bump 产生的提交），GitHub 会跳过该次 push 的所有工作流，
包括标签触发的 release.yml。这时改成手动 dispatch（标签必须已推送且与 `Cargo.toml` 版本一致）：

```bash
gh workflow run release.yml -f tag=v0.2.0
```

## 性能（超大型 SVN 项目）

针对 10 万+ 文件的工作副本做了针对性优化：

- 文件树构建为 O(n)（一次 HashMap 装配）
- 树 / Diff / Blame 渲染虚拟化：每次绘制只处理可见窗口
- 目录暂存计数缓存，导航时零重算
- `cargo bench --bench tree`（criterion 基准）+ `cargo test perf`（CI 时间门禁，防止复杂度回归）

## 设计说明

架构参考了 gitui：

- `src/main.rs` — 终端初始化、事件循环（`crossbeam_channel::select` 多路复用输入 / 异步 svn 结果 / spinner 时钟）
- `src/app.rs` — 应用状态、标签页、弹窗栈、异步操作分发（对应 gitui 的 `App`/`Gitui`）
- `src/queue.rs` — 组件间事件队列（对应 gitui 的 `Queue` + `NeedsUpdate`）
- `src/svn/` — svn 命令行封装与输出解析（对应 gitui 的 `asyncgit`）：所有操作在线程中执行，通过通道回传结果
- `src/components/` — 文件树、Diff、日志、Blame、提交输入、帮助等组件（对应 gitui 的 `components/`）
- `src/popups/` — 确认、消息、输出查看、全屏 Diff 等弹窗（对应 gitui 的 `popups/`）
- `src/keys.rs` — 快捷键集中定义（对应 gitui 的 `keys/`）

SVN 没有 git 那样的暂存区，因此「暂存」被实现为**提交集**：标记要随下一次提交一起提交的文件；未版本化文件暂存时自动 `svn add`；从磁盘删除（`!` 缺失）的文件/目录暂存时自动 `svn rm` 调度删除，这样删除才能随提交入库（`svn commit` 对缺失路径只会静默跳过）；提交集为空时拒绝提交。撤销误加的 add 用 `svn revert`（状态页对 `A` 路径按 `a` 或 `r`，确认后执行），普通新增文件会留在磁盘上变回未版本化。

## 测试

```bash
cargo test                 # 单元/集成测试（部分用例会创建真实临时 SVN 仓库）
cargo llvm-cov             # 覆盖率报告（需要 cargo-llvm-cov + llvm-tools-preview）
cargo clippy --all-targets # 零警告
cargo deny check           # 依赖审计：RUSTSEC 漏洞 / 许可证 / 来源 / 重复版本（需要 cargo-deny）
```

测试策略：

- **解析器/模型**：构造 svn 输出样本做单元测试；
- **UI 组件**：用 `ratatui::TestBackend` 离屏渲染 + 合成 crossterm 事件驱动交互；
- **svn 命令层**：测试中 `svnadmin create` 临时仓库，真实执行 status/diff/log/blame/add/revert/commit/update/list/cat；
- **App 状态机**：直接喂入 `AsyncSvnNotification` 与 `InternalEvent` 覆盖全部分支，含错误路径；
- **事件循环**：用 `run()` 泛型化 + TestBackend 驱动到退出。

已在 macOS (svn 1.14.5) 上验证完整流程。
