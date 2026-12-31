# agent.md

面向 AI 编码助手 / 贡献者的仓库指南。先读这个文件，再动代码。

## 项目概况

`svnui` 是一个受 [gitui](https://github.com/gitui-org/gitui) 启发的 SVN 终端 UI 客户端，
用 Rust + ratatui 编写。

**关键约束（务必遵守）：**

- 这是 **SVN** 项目，不是 git。所有版本控制操作通过 `svn` CLI 完成（见 `src/svn/mod.rs`），
  代码里绝不能出现 `git` 命令或 git 语义（索引、HEAD、rebase 等）。
- SVN **没有暂存区**。"暂存"被实现为**提交集**（`StatusTreeComponent::staged: HashSet<String>`），
  界面上的提交集标记是**名字前的绿色 `*`**（`staged_marker()`，行背景 `staged_bg` 只是辅助，
  选中行不显示背景，所以标记必须独立可见；目录按"自身条目 + 全部子孙都已暂存"判定）：
  只有加入提交集的路径才会随下一次 `svn commit` 提交；未版本化（`?`）文件暂存时自动
  `svn add`；缺失（`!`）文件/目录暂存时自动 `svn rm` 调度删除（否则 `svn commit` 会静默
  跳过缺失路径，删除永远进不了版本库）；提交集为空时拒绝提交（确认弹窗前与
  `perform_confirmed` 双重拦截）。
  提交集含目录路径时 commit 自动带 `--depth empty`（按扩展后的提交目标判定），目录 target
  只提交自身改动、不递归卷入未列出的子孙；提交前 `expand_commit_paths()` 会扩展目标：
  拉入新增（A）祖先目录（否则 svn 报 E200009），并把"新增目录 target"展开为其新增子孙
  （否则 --depth empty 会提交空目录、把子文件留在工作副本）；`svn add` / `svn rm` 失败
  的路径会从提交集回滚（`unstage_paths()`）。SVN 没有 un-add，撤销 add 的唯一办法是
  `svn revert`：`a` 在选区没有 `?` 可加时对 `A` 路径弹确认并走 revert（全 `A` 的 revert
  确认文案是 "Undo add?"，不是通用的 "discards modifications"）；普通新增文件 revert 后
  留在磁盘上变回 `?`，带历史的 `A +`（外部 `svn cp`）revert 会删掉文件，所以必须确认。
  缺失目录可整树暂存：`svn rm` 会把整棵子树
  调度为 D，目录 target 的 `--depth empty` 提交会连同子孙删除一起入库（验证于 svn 1.15.0）。
- 状态树支持 `.svnignore`（工作副本根目录，.gitignore 语法，见 `src/ignore_filter.rs`；`App` 在 `svn info` 成功后会把工作目录重定位到 WC 根目录）：
  命中的条目不展示也不可操作，标题栏显示 `[N hidden by .svnignore]` 提示；`4` 键打开
  内置编辑器标签页（`ignore_editor.rs`），带实时语法检查。
- 禁止使用 `unsafe`。新代码必须通过 `cargo clippy --all-targets -- -D warnings`（CI 门禁）。
- **只读边界**：不实现冲突解决（不做 `svn resolve`；`x` 只展示 `svn info` 里的冲突详情）；仓库浏览标签页只允许 `svn list/cat/log`，禁止 copy/delete/mkdir/switch/update 等写操作。

## 目录结构

```
src/
├── main.rs           入口：终端初始化（raw mode + alternate screen + bracketed paste）、
│                     事件循环（crossbeam select 多路复用输入/异步/时钟；输入线程丢弃
│                     KeyEventKind::Release 事件）
├── app.rs            App 状态机：标签页、弹窗栈、异步通知分发、绘制入口
├── queue.rs          InternalEvent 队列（组件→App 的通信）+ NeedsUpdate 位标志
├── status.rs         Status 标签页聚合（文件树 + Diff 面板 + 提交输入栏 + 焦点切换）
├── keys.rs           快捷键集中定义（key_match(ev, KeyAction) -> bool）
├── strings.rs        用户可见字符串（集中管理）
├── ignore_filter.rs  .svnignore 支持（gitignore 语法，匹配用 ignore crate）
├── identity.rs      判定“当前提交作者”（SVN 无 whoami：svn auth 的 realm→host
│                     匹配 → 无 URL realm（file://）→ OS 用户名兜底；纯函数、无 IO）
├── svn/
│   ├── mod.rs        Svn 客户端：所有命令在后台线程执行，经 channel 回传 AsyncSvnNotification
│   ├── parser.rs     svn status/log/blame/diff 纯文本解析器（纯函数、无 IO）
│   └── models.rs     数据结构：StatusEntry / LogEntry / BlameLine / ParsedDiff ...
├── components/
│   ├── mod.rs        DrawableComponent trait、EventState、Context
│   ├── status_tree.rs  文件树（目录折叠、暂存、路径过滤、平铺视图 `f`）——最大的组件
│   ├── status_flat.rs  平铺视图的路径显示（目录缩写、碰撞回退全路径、中间省略）
│   ├── diff_view.rs  可滚动 Diff 视图（状态页与全屏弹窗共用；h/l 横向滚动看长行；
│   │                 [/] 在多文件 diff 中按文件节跳转——边界取 parser 判出的 Header 行；
│   │                 w 只看纯空白改动；f 看整个文件（工作副本或该修订版本））
│   ├── commit.rs     提交信息输入栏（tui-textarea-2，Tab 回填最近提交信息：
│   │                 自己的提交优先、他人置灰，行首固定 10 列显示作者，回填只插消息；
│   │                 设计见 docs/design-commit-history-picker.md）
│   ├── log.rs        日志标签页（修订列表滚动分页 + 详情 + 关键字筛选 + 多选合并 diff；
│   │                 m 只显示当前用户：最近 200 修订内筛选 + 后台每批 20 条自己的提交预取）
│   ├── log_search.rs 提交搜索弹窗（输入时实时筛选，回车 svn log --search 全历史搜索）
│   ├── status_filter.rs 状态文件过滤弹窗（输入时实时筛选，回车保留，Esc 还原；Esc 在状态页清除筛选）
│   ├── file_log.rs   文件/目录历史弹窗（svn log -v -- path；c 切换 --stop-on-copy）
│   ├── file_finder.rs  模糊文件搜索弹窗（svn list HEAD + status 修正本地增删，fuzzy-matcher 匹配）
│   ├── repo.rs        只读仓库浏览标签页（list/cat/log：trunk/branches/tags、文件预览、路径 log）
│   ├── blame.rs      blame 弹窗（/ 增量搜索 + n/N 跳转 + 光标行 Enter 看该修订中该文件的
│   │                 diff + h/l 横滚）
│   ├── patches.rs    补丁标签页（列出 patch 目录、预览/应用/删除补丁；patch_dir() 解析存储目录，
│   │                 SVNUI_PATCH_DIR 可覆盖）
│   ├── ignore_editor.rs  第 4 标签页：.svnignore 编辑器（tui-textarea 多行编辑；每次编辑用
│   │                 ignore crate 的 GitignoreBuilder 逐行语法校验，错误显示在底部面板；
│   │                 Ctrl+s 保存并触发状态刷新；dirty 时 F5 拒绝重载；Esc 返回状态页）
│   ├── text_search.rs 可复用的增量搜索状态（diff/blame 弹窗共用）
│   ├── text_view.rs  可滚动文本视图基座（滚动/横滚/搜索/footer 布局;diff/blame 共用）
│   ├── which_key.rs  非模态快捷键提示面板（Ctrl+h 开关，按上下文与 HintState 过滤可用提示，Global 紧凑流式行，底部状态栏上方）
│   └── help.rs       帮助弹窗
├── popups/           确认 / 消息 / 输出查看 / 全屏 Diff / 变更路径选择弹窗（enum Popup 分发，无 downcast）
├── ui/               渲染辅助（滚动、行绘制、弹窗矩形）+ 主题
└── test_support.rs   测试支撑：临时 SVN 仓库（TestRepo）+ TestBackend 渲染辅助
deny.toml             依赖策略（cargo-deny：RUSTSEC 漏洞、许可证白名单、来源与重复版本）
.github/workflows/     ci.yml（fmt/clippy/deny/test/coverage/build/stress——压测 job 浅克隆轮换的
                       开源仓库经 git2svn 转换后无头驱动）+ bump.yml（push 自动 bump
                       补丁版本并发版）+ release.yml（Tag 触发发布，也供 bump.yml 调用）
                       + reconcile.yml（push 时检查 tag / Release 是否齐全）
```

## 架构要点（与 gitui 的对应关系）

| svnui | gitui |
|---|---|
| `src/app.rs` | `App` + `Gitui` |
| `src/queue.rs` | `Queue` + `NeedsUpdate` |
| `src/svn/`（线程 + channel） | `asyncgit` crate |
| `src/components/*` | `components/` |
| `src/popups/*` | `popups/` |
| `src/keys.rs` | `keys/` |

**事件流：**
1. 输入事件 → `App::handle_input` → 弹窗栈优先 → 当前标签页 → App 级快捷键；
2. 组件把动作 push 到 `Queue`（`InternalEvent`），App 在 `handle_queue_events` 中消费；
3. SVN 操作全部异步：`Svn::status()` 等在后台线程跑 `svn`，结果经 `AsyncSvnNotification`
   回到 `App::handle_async`；`pending` 计数驱动 spinner。`Status`/`Log` 通知携带单调请求序号，
   App 只应用序号不小于最近已应用值的结果，乱序到达的旧快照直接丢弃（防止旧 status 回退
   状态树并误剪提交集、旧 log 覆盖正在显示的搜索结果）。

## 性能（超大型工作副本）

目标：10 万+ 文件的项目不卡死。核心措施：

- `build_tree` 为 O(n)：一次性 HashMap 建节点 + 索引装配 + 排序；
- 虚拟化渲染：文件树 / 日志列表 / Diff / Blame 每次 draw 只构建可见窗口（O(屏幕高度)）；
- `dir_staged_counts` 缓存：按目录的暂存计数只在暂存集合或条目变化时重算；
- 提交路径索引一次构建：`expand_commit_paths`/`expanded_commit_targets` 不再对每个路径线性扫描；
- add/commit/revert 超过 128 个路径时走 `svn --targets` 临时文件，避免 ARG_MAX；
- `cargo test perf` 是 CI 强制的带时间预算回归测试，复杂度回归会被门禁拦下；
  `cargo bench --bench tree`（criterion，release）提供本地精确数据。

## 常用命令

```bash
cargo build                 # 开发构建
cargo test                  # 全量测试（部分用例会创建真实临时 SVN 仓库）
cargo bench --bench tree    # criterion 性能基准
cargo test <name>           # 跑单个测试
cargo llvm-cov --fail-under-lines 80   # 覆盖率门禁（与 CI 一致）
cargo clippy --all-targets -- -D warnings   # 零警告门禁
cargo deny check            # 依赖审计门禁（RUSTSEC/许可证/来源/重复版本；需 cargo-deny）
svnui --log-file /tmp/svnui.log   # 诊断日志：svn 子命令/耗时/错误（不含提交信息/密码）
# 运行中的 update/switch/cleanup 可用 Ctrl+x 取消（确认后 kill svn；commit 不允许取消）
cargo fmt --all --check     # 格式门禁
```

## 编码约定

- 错误处理：内部使用 `Result<_, String>`（svn stderr 文本），UI 层显示在消息弹窗。
- 组件实现 `DrawableComponent`（`draw(&self, ...)` + `event(&mut self, ...)`）；
  `draw` 是 `&self`——需要可变状态（滚动偏移等）用 `Cell`。
- 文本输入用 `tui-textarea-2`，不要手写字符宽度计算。
- 终端 buffer 会丢弃控制字符：凡展示文件/命令原始内容，必须先用 `ui::expand_tabs` 把 tab
  展开成空格（4 列停点、按显示列计宽），否则缩进整个丢失。**不要**用 `→` 之类的可见标记
  标 tab：每行都有缩进时满屏箭头，纯属干扰（GitHub 的 diff 也是直接渲染成空格）。
  代价是纯空白改动（空格增删/移动、tab↔空格）展开后会变成两行一模一样，所以 diff 视图对
  "只差空白"的 +/- 行对做**底色标记**（`diff_view::prepare_content`）：`ws_only_difference`
  先按**原始文本**比较（去掉空白后相同才算），取公共前后缀得到差异区间，只给其中的**空白
  单元格**上底色——删除侧 `palette::WS_REMOVED_BG`（暗红）、新增侧 `WS_ADDED_BG`（暗绿）、
  区间内由 tab 产生的单元格再覆盖成 `WS_TAB_BG`（中性灰，与空格区分）。
  **绝不用 `·`/`→` 这类可见字符表示空白**（TUI 原则：不可见字符不该用可见字符表达；
  gitui 直接展开成 2 空格、tig 用 diff-highlight 的底色，都是这个思路）。只标空白、
  不标差异区间里的正文，避免暗底上的前景色不可读。标记结果落在 `DiffLine::ws_only`
  （`Option<WsMark>`：空白区间 + tab 区间，由视图填写，parser 恒为 `None`），它同时是
  `w` 过滤器（只看纯空白改动）的判据——过滤重建显示行集（保留文件/hunk 头）并记录
  行映射（`filter_rows`），完整 diff 暂存在 `DiffView::full`；切换时按"当前顶行对应的
  原始行"恢复滚动位置（横向偏移与搜索也保留/重算），大 diff 不会跳回第一行。
- 组件不应直接持有 `Svn`；通过 `Context.queue` push `InternalEvent`，由 App 执行命令。
- 新增快捷键：在 `keys.rs` 加 `KeyAction` 变体 + `key_match` 分支，在 `action_label()` 补显示标签，并更新 `all_binding_groups()`（帮助页，按上下文分组）与 `context_hint_groups()` 对应的短描述表/`HintWhen` 条件（which-key 面板）；新增 `HintWhen` 时同步 `HintState::allows()`、`HintState` 字段与 `App::which_key_state()`。
- 新增用户可见文本：加到 `strings.rs`。
- 弹窗加进 `popups/mod.rs` 的 `enum Popup`，不要在 App 里用 downcast。
- 依赖策略：简单逻辑手写，不引入新 crate；只有复杂且易错的逻辑才引入流行的纯 Rust
  库——需无 unsafe、无 build script、维护活跃。该策略由 `deny.toml`（cargo-deny）在 CI 中
  强制执行：新增依赖若带漏洞、非白名单许可证、git/第三方 registry 来源或通配版本号会直接
  失败；重复版本（`multiple-versions`）只告警。
- 测试也不要碰进程环境变量（edition 2024 下 `env::set_var` 是 unsafe fn，本仓库禁用
  unsafe）：像 `patch_dir` 这类依赖环境的逻辑要拆出纯函数（如 `resolve_patch_dir`），
  测试直接给纯函数传参。
- 配色统一走 `src/ui/style.rs` 的 `palette` 语义色板，组件不得硬编码颜色：
  绿色 = 安全（新增/成功/提交集）、橙色 = 警告（修改/未版本化/落后）、红色 =
  危险/错误（删除/冲突/缺失/失败）、灰色 = 不重要的辅助信息（忽略项/日期/行号/
  提示）。焦点与标识（边框、修订号、作者）用强调色 cyan，不承载状态语义；blame
  的按修订轮换色是身份色板，同样不承载状态语义。新增颜色先加进 `palette`/`Theme`，
  并同步 `style.rs` 里的语义测试。

## SVN 输出格式要点（解析器已处理，改代码前先读）

- **最低版本 1.8**(`svn::MIN_SVN_VERSION`)：由用到的最新特性决定——`svn log --search`
  (1.8)、`svn patch`(1.7)。启动时 `App::start` 异步发 `check_info` + `version` 两个请求，
  版本低于门槛时弹非致命警告（`AsyncSvnNotification::Version` 失败本身不致命，svn 缺失由
  check_info 致命报错）。客户端版本同时显示在 `i` 仓库概览弹窗里。
- 所有 svn 子进程（含测试辅助）只能从 `Svn::run_in` / `test_support::svn` 发起，
  它们固定 `env_remove("LC_ALL")` + `LC_MESSAGES=C` 保证英文输出。**禁止改成 `LC_ALL=C`**
  （会把 native 编码固定为 ASCII，破坏非 ASCII 的提交与日志显示）。
- `svn commit` 必须带 `--encoding UTF-8`（`-m` 消息是 UTF-8 字节）。
- `svn status`：7 列状态字符后接路径（路径从第 8 个字符开始，验证于 svn 1.14.5）；
  Windows 上输出可能是 `dir\file`，解析器统一归一化为 `/`，树的路径逻辑只认 `/`。
  工作副本有冲突时输出尾部固定带 `Summary of conflicts:` 块，解析器显式跳过。
  属性冲突标在**第 2 列**（` C`），`StatusEntry::is_conflicted` 覆盖第 1/2/7 列。
  `svn status` **不会递归未版本化目录**（连 `--depth infinity` 也只输出 `? dir` 一行），
  所以状态树展开 `?` 目录时由 `StatusTreeComponent::read_dir_entries` 直接读磁盘
  （跳过 `.svn`、符号链接按文件处理、非 UTF-8 名称跳过，并应用已保存的 `.svnignore`）；
  `set_root()` 提供路径基准，`update_with_filter()` 保存过滤器并在 status 刷新后由
  `synthesize_expanded()` 重建所有已展开的 `?` 目录（必须在剪提交集之前，否则 `?` 目录里
  已暂存的子文件会被状态快照剪掉；`prune_staged()` 对“存在磁盘上、且祖先仍是 `?` 目录”
  的无条目路径也不剪）。`files_under()` 对 `?` 目录只返回目录自身：`svn add dir` 本就
  递归，同一批目标里再带子项会报 E200009。StageAll/ToggleStage 仍把整棵子树的路径放进
  `AddFiles`（失败回滚要完整列表），由 App 在发命令前用 `collapse_add_targets()` 压成
  目录目标；单独暂存这类子文件走 `svn add --parents`（`Svn::add`），由 svn 补上缺失的父
  目录，提交时 `expand_commit_paths()` 再把 A 祖先拉进目标列表。
- `svn log`：必须显式传范围 `-r HEAD:0 -l N`（`HEAD:1` 在 r0 空仓库上报 E160006）。
  `m` 的“我的提交”没有服务端作者过滤：初次扫描最近 200 个修订后在本地按 author 精确过滤，
  后台翻旧页时按 200 修订一块扫描直到凑够 20 条匹配或到历史起点（`LogPage.next_before` 是排他游标，
  按 `next_before - 1:0` 继续，不能在过滤后的最老修订上继续翻页，否则会跳过其他人的修订区间）。
  消息体严格按 header 的 `line_count` 行数消费——消息内含恰好 72 连字符或形似
  `r99 | ... | ...` 的假 header 行都不会截断条目或产生幻影 revision；author 含
  ` | ` 时 header 从两侧向中间解析（rev 左取、line_count/date 右取）。
  初始页由 `commit::HISTORY_SCAN_LEN`（100 条）决定——Tab 回填扫描的就是这 100 条；
  分页 `log_more` 遇 E195012（路径在该 revision 不存在，子目录 checkout 的历史起点）
  视为历史耗尽：静默收尾不弹错误框（`history_exhausted` 标记，完整重载时复位）。
- `svn auth`（1.9+；1.8 无此子命令，失败必须静默降级）：列出本地缓存凭据，不联网；
  不加 `--show-passwords` 就不会读 keychain。网络仓库的 realm 带 URL 前缀
  （`<https://host:443> myrepo`、`<svn://host:3690> myrepo`），可按 host 与 repo_root
  匹配；`file://` 仓库的 realm 是裸 UUID，只能靠“无 URL realm → OS 用户名”兜底。
  **别的服务器的证书一律不用**（同名账号可能是同事），宁可判不出。
  SVN **没有**“当前用户”查询，也没有 `svn info --show-item` 可用的用户项
  （`last-changed-author` 是“最后一次改动者”，刚 checkout 时为空）。
  兜底之上的校正：提交成功后 `App::learn_author` 把新修订（`Committed revision N`）的
  作者当成自己（对 SSPI/GSSAPI/外部凭据管理器这类 svn 缓存看不到账号的情况必要）。
- `svn log --search` **不能带 `-l`**：与 `--search` 同用时 `-l N` 限制的是**扫描的修订数**
  （最新 N 条），而不是返回的匹配数——带上它搜索就退化成"只搜最近 N 条"。
  `--search` 是 glob 语法、大小写不敏感，匹配作者/日期/提交信息/变更路径。
- `svn diff` 对未版本化文件返回 E155010 错误而不是空输出——`Svn::diff` 回退为直接读文件内容。
- `svn blame` 格式：`%6s %10s %s`——修订号右对齐**至少** 6 字节（7 位修订号会溢出右移），
  作者字段**恰好** 10 字节（超长直接字节级截断，可能切断多字节字符）。必须按固定字节列
  解析（`parse_blame(&[u8])`)，否则含空格的作者名会被当成内容；各字段单独 lossy 解码，
  截断乱码只影响作者不影响内容。作者真名靠同线程追加的 `svn blame --xml` 合并
  （`parse_blame_xml` + `merge_blame_authors`；XML 里没有行内容，所以两份都要）。
  合并按 XML 的 `line-number` 行号匹配而非按位置 zip，行号对不上时整体放弃合并、
  保留文本侧作者（两次子进程调用之间文件被外部改动时不错位）。
- `svn diff` 输出含属性变更段（`Property changes on:` + `## -0,0 +1 ##` hunk 头）时
  解析器重置行号计数，属性段不编文件行号。
- `svn info` 的 `Revision` 是工作副本根目录的 BASE 修订（SVN 是混合修订工作副本）；
  分支名取 `Relative URL`（去掉 `^/`）。
- `svn switch` 的目标必须与工作副本 URL 共享祖先（通常就是同一父目录下的兄弟），
  否则报 E195012；候选目标用 `svn list ^/` 再枚举 `^/branches`、`^/tags`（caret 表示法
  解析到仓库根，任意 wc 子目录都可用；列不存在的目录报 W160013 + E200009，按"没有
  这个目录"忽略而不是整体失败）。切换显式带 `--accept postpone`（非交互默认值，写明
  以免被误解为会弹提示阻塞）。切换后分支/URL 已变，必须重新 `svn info`——走非致命的
  `RefreshInfo`，不能复用 `check_info`（那里失败会置 fatal_error，把切换后的瞬时
  网络错误变成启动级致命错误）。
- `svn list -R` 必须带 `.@HEAD` peg，否则按 wc 根目录的 BASE 修订列举。
- 整个文件视图（diff 里按 `f`）：待提交的 diff 要显示**工作副本**内容，必须直接读磁盘——
  `svn cat <wc路径>` 返回的是 pristine 的 BASE 版本，不是本地修改；历史 diff 用
  `svn cat -r <rev> -- path@`（空 peg 防 `@` 文件名），多文件 diff 取光标所在行之上最近的
  `Index:` 段（`DiffView::file_at`），range diff 取 `to`（差异指向的状态），补丁预览没有
  对应文件所以不响应。二进制（含 NUL）与超过 8 MiB 的文件拒绝展示，避免把大块数据塞进 UI；
  内容在 worker 线程解析成 `Context` 行（`parse_file_content`），`F5` 在原弹窗里重读而不是
  再开一个。整文件视图是**全上下文 diff**：`DiffView::file_overlay_at(行)` 只取光标所在
  `Index:` 段的标记（多文件 diff 不能把别的文件的改动涂上来），`apply_file_overlay` 把新增行
  标成 Added、被删行按插入点插回（末尾用 `u64::MAX` 哨兵），overlay 随 `DiffSource::Blob`
  保存，所以 `F5` 重读后配色仍在。
- `svn cleanup` 成功时**不输出任何内容**（验证于 svn 1.14.5）：结果通知不带文本，成功用
  消息弹窗而不是输出弹窗。只做"删写锁"修复，**绝不能**加 `--remove-unversioned` /
  `--remove-ignored` / `--vacuum-pristines`（那些会删文件与 pristine）。target 用 `svn info`
  的 Working Copy Root Path（同样带空 peg）：从子目录启动也能修整个 wc，也与确认弹窗
  显示的路径一致；拿不到 info 时退回不带 target 的 cwd。它是写操作，必须走
  `spawn_mutating`（与 add/commit/update/switch 串行），不能和自身进程互相踩锁。
  svn 的 E155004/E155037（"locked; try performing 'svn cleanup'"）在 `App::show_error`
  统一追加"按 `C` 清理"提示——所有 svn 错误路径都过这一个漏斗。`C` 是**全局键**
  （不是状态页键）：锁是在哪个标签页的操作上冒出来的无法预料，弹窗/文本输入会先消费按键。
- 文件名含 `@`（如 systemd 的 `foo@.service`）：log/blame/info/add/revert/commit
  都必须给路径追加空 peg（`path@`，见 `Svn::peg`），否则报 E205000/E200009；
  **工作副本 `svn diff` 例外**——它根本不接受带 peg 的 wc 目标（E155010），但不带 peg 时会把
  无效的 `@xxx` 后缀当普通路径处理，所以工作副本 diff 不传 peg；`svn diff -c`（单修订 diff）
  必须传空 peg，否则会把 `foo@.service` 的 `.service` 当成铆钉版本解析（验证于 svn 1.14.5）。
- `svn commit -m "docs"` 这类"像路径"的消息在部分 svn 版本会报 E205005，需要 `--force-log` 或用更长文本。
- `svn revert` 一个刚 add 的文件：取消 add，文件留在磁盘上（变成 `?`）；带历史的
  `A +`（copy）revert 会把文件从磁盘删掉（验证于 svn 1.14.5）。
- `svn commit` 对缺失（`!`）目标**静默跳过**，不报错也不删除——提交删除必须先 `svn rm`
  调度。`svn rm` 对缺失文件/目录（含整棵子树，重叠的 dir+child target 也接受）以及
  "add 后又被从磁盘删掉"的文件（直接撤销 add）都成立；`svn status` 会把整棵被删目录
  折叠成目录自身的一行 `D`（验证于 svn 1.15.0）。
- `svn patch` 已验证（svn 1.14.5）同时接受 `--` 分隔与补丁路径尾部空 peg——补丁文件名
  以 `-` 开头或含尾部 `@` 后缀（如 `fix@HEAD.patch`）时也不会误解析，`apply_patch` 两个都带。

## 测试策略

- **解析器/模型**：构造输出样本做单元测试。
- **UI 组件**：`test_support::render` 用 `ratatui::TestBackend` 离屏绘制 + 合成 crossterm 事件。
- **svn 命令层**：`TestRepo` 用 `svnadmin create` 建临时仓库，真实执行
  status/diff/log/blame/add/revert/commit/update/list/cat（本机无 svn 时测试自动跳过）。
- **App 状态机**：直接构造 `AsyncSvnNotification` / `InternalEvent` 喂给
  `handle_async` / `handle_queue_events`，覆盖 Ok/Err 全部分支。
- **事件循环**：`run()` 已泛型化，可用 `TestBackend` 驱动到退出。

## 压力测试（stress harness）

`scripts/stress_test.sh` + `tests/stress.rs`：用 git2svn 把真实 git 仓库（默认
`~/dev/github/openless` 当前分支；`STRESS_GIT_URL` 可 shallow 克隆远程仓库，CI 的
stress job 用它在 redis/clap/slugify 间轮换）转成 `target/tmp/stress/svn-repo`（约 1-2
分钟，先 wipe 再重建），检出 `target/tmp/stress/wc`，然后以无头方式驱动真实的 `App`：
合成 crossterm 按键走与 main.rs 完全相同的泵（input → handle_queue_events →
maybe_request_diff；异步通知 → handle_async → …），确定性 PRNG（xorshift64*，
无 rand 依赖）随机执行滚动/提交信息/修订 diff + 页内搜索/文件查找 + blame + 搜索/
日志全历史搜索/改文件 + 提交或还原/存删补丁/F5 刷新（偶发 svn update）/repo info(i)/
日志标记(space)/文件历史(t)。每轮断言：无 panic、`pending` 在超时内归零、无意外
错误弹窗、无残留弹窗；失败信息带 seed 可复现。harness 挑选修改目标时跳过符号链接
（append 会穿透到目标文件，破坏逐文件追踪）。

**tree parity 校验**（checkout 之后、压测之前，`STRESS_TREE_CHECK` 控制）：
git 仓库只是素材来源，转换若静默丢文件/截断内容，App 层断言发现不了——所以先比对
git 分支与 svn wc 的一致性再开跑。文件清单：`git ls-tree -r <branch>`（排除
gitlink/submodule，git2svn 不转换）vs `svn list -R .@HEAD`（滤掉目录）；文件内容：
逐文件 `git cat-file blob` vs wc 文件（基准是分支 blob 而非可能脏的 worktree；
symlink 比对 target 文本；可执行位与空目录不比对）。不一致默认直接失败
（`STRESS_TREE_CHECK=warn` 降级为警告、`=off` 跳过）。

```bash
scripts/stress_test.sh                    # 完整跑（默认 200 轮）
SVNUI_STRESS_ROUNDS=30 scripts/stress_test.sh   # 快速验证
```

环境变量：`STRESS_GIT_REPO` / `STRESS_GIT_BRANCH`（转换哪个 git 仓库/分支）、
`SVNUI_STRESS_ROUNDS`、`SVNUI_STRESS_SEED`、`STRESS_TREE_CHECK`（fail/warn/off）、
`GIT2SVN_DIR`。
**CI 不会运行它**：`tests/stress.rs` 仅在 `SVNUI_STRESS=1` 且 `SVNUI_STRESS_WC`
指向合法工作副本时才真正执行，否则直接跳过（pass）。

注意事项：
- git2svn 需包含 f7011b6 或更新（每个 worker 独立 Repository 句柄）；更旧版本并发
  转换会偶发 "object not found"，可加 `GOMAXPROCS=1` 规避。
- 想要"恰好约 1000 提交"的仓库，可从本地大仓库截断历史（示例：
  `git clone --no-local file://<repo> dst && cd dst && b=$(git rev-list
  --first-parent HEAD | sed -n 1000p) && git replace --graft $b &&
  git filter-branch -f -- --all && git replace -d $b && rm -rf refs/original`），
  浅克隆（--depth）go-git 无法读取，不要用。

## 演示素材录制（README 截图/GIF）

一条命令全量重录：`scripts/record_demos.sh`（`SVNUI_DEMO_ONLY=<name>` 只重录单个；首次运行自动调
`scripts/setup_demo_env.sh` 搭建演示环境）。产物进 `docs/screenshots/`（README 引用），中间产物在演示目录 `out/`。

本机已装好的工具链（asciinema/agg 静态二进制、git2svn、spdlog SVN 源仓库）、
crates.io USTC 镜像与重建步骤见 `docs/dev-environment.md`。

组成：
- `scripts/record_demo.py` — pty 按键驱动。`.demo` 脚本 DSL：`wait <秒>` / `type <文本>` /
  `key <enter|esc|tab|space|...>` / `ctrl <字母>` / `snap <名字>`（截图时间点，写 sidecar JSON）。
  带 watchdog（SIGALRM 兜底 SIGKILL），不会挂死录制会话。
- `scripts/demos/*.demo` — 各功能的演示脚本（已入库；改 UI 后同步更新）。
- `scripts/setup_demo_env.sh` — 搭建 `$SVNUI_DEMO_DIR`（默认 `/tmp/svnui-demo`）：
  hotcopy 源 SVN 仓库（`SVNUI_DEMO_SRC_REPO`，默认 `~/dev/spdlog-svn-repo`，spdlog 公开
  历史的 git2svn 转换；commit 演示会真实提交进这个一次性副本）→ checkout trunk →
  施加 4 处手工改动（`M example/example.cpp`、`D include/spdlog/fmt/fmt.h`、
  `M include/spdlog/spdlog.h`、`? notes.txt`）→ `wc-base` 快照（每次录制前 rsync 重置 wc）。
- `scripts/record_demos.sh` — 依赖检查（asciinema/agg/Pillow/release 二进制）→
  逐 demo：`asciinema rec --headless` 出 `.cast` → agg 渲染 GIF → 每个 `snap` 点用
  `agg --select <t>s` 渲染确定性 PNG（注意 snap 用 `--idle-time-limit 1000000` 保持
  原始时间轴，主 GIF 则压缩空闲时间）。可调：`SVNUI_DEMO_SIZE`（默认 110x32）、
  `AGG_THEME`、`AGG_SPEED`。

注意事项：
- 驱动会剔除 `NO_COLOR` 并设 `TERM=xterm-256color`（crossterm 尊重 NO_COLOR，否则录制无色）；
- 异步操作后的消息弹窗（"Added to version control"、"Reverted" 等）除 `j/k` 滚动外，
  任意按键都会关闭并吞掉下一个按键——`.demo` 脚本在这类操作后要先 `key esc`；
- 提交信息输入框聚焦时 `q` 是文本输入而非退出，退出前先 `key esc` 切回焦点；
- 换演示源仓库（非 spdlog）时要同步改 `.demo` 脚本里的文件名/搜索词。

## CI/CD

- **ci.yml**：fmt → clippy(-D warnings) → deny(cargo-deny) → test(Linux/macOS/Windows) → coverage(≥80%) → 三平台 release 构建。
  修改任何代码都必须让这些 job 全绿。依赖策略见 `deny.toml`；新发布的 RUSTSEC 公告
  可能让 deny job 在无代码改动时变红——修依赖，或在 `deny.toml` 里带理由 ignore。
- **bump.yml**：每次 push 到 master/main 自动 bump 补丁版本：改 `Cargo.toml` version +1、
  提交（`[skip ci]` 防自触发）、打 `vX.Y.Z` 标签推送，然后调用 release.yml 发布。
  同分支多次 push 按 concurrency 串行排队，任务开始时 checkout 分支最新 tip 并
  `git reset --hard origin/<branch>`，避免排队任务算出过期版本号。
- **release.yml**：推送 `v*` 标签触发（也供 bump.yml 复用）；先校验标签与 Cargo.toml 版本一致，
  再构建 Linux/macOS/Windows 二进制并创建 Release。发版流程见 README「发布新版本」。
  注意：`cargo build --locked` 要求 Cargo.lock 与 Cargo.toml 版本同步（bump.yml 用
  `cargo check` 重写 lock；手动改版本号发 tag 前必须同步提交 Cargo.lock）。
  README 的 Release 徽章指向 bump.yml（可复用工作流的运行记录归属调用方，
  release.yml 徽章不反映实际发布状态）。
- **reconcile.yml**：每次 push 到 master/main + `workflow_dispatch`；读 `Cargo.toml` 版本，
  缺 `vX.Y.Z` 标签就补打，缺 Release 就调用 release.yml 补发，已发布则 no-op。
  与 bump.yml 共用 concurrency 组避免抢同一个标签。不要手动提交带 `[skip ci]` 的版本
  bump 并和代码一起 push：GitHub 会跳过那次 push 的全部 workflow（bump.yml 和
  reconcile.yml 都不跑）。
