# Which-key 快捷键提示面板 设计调研

> 状态：调研稿（尚未实现）
>
> 涉及模块：`src/keys.rs`、`src/app.rs`、`src/main.rs`、新增 `src/components/which_key.rs`、`src/popups/mod.rs`、`src/ui/style.rs`、`src/strings.rs`
>
> 面向读者：维护者、后续实现该特性的贡献者

---

## 1. 背景与需求

目标：实现类似 Emacs **which-key** 的快捷键提示机制，让用户不必背诵全部快捷键：

1. **手动触发**：按一个全局快捷键弹出面板，列出**当前上下文**可用的操作；
2. **空闲触发**：一段时间没有任何用户输入后自动弹出同一面板；
3. 面板展示的是"此刻真正可用"的按键（随标签页、焦点窗格、弹窗、运行状态变化）；
4. 非阻塞：面板只是提示层，不能像模态弹窗那样吞掉下一次按键，也不能打断正在进行的输入。

现状（调研结论）：

- 快捷键集中在 `src/keys.rs`：`KeyAction` + `key_match()` 负责"键 → 动作"匹配，`all_binding_groups()` 维护一份**静态**的帮助列表（`?` 弹窗使用）；
- 每个标签页各自手写一行状态栏提示 `HINTS`（`status.rs` / `log.rs` / `patches.rs` / `ignore_editor.rs` / `repo.rs`），与帮助列表、与 `key_match` 三处各自维护，**已经存在漂移风险**；
- 没有"当前上下文"的抽象：`App` 知道 `active_tab`、弹窗栈 `popups`、`status.focus`（`PaneFocus`）、日志/仓库的焦点窗格，但没有任何结构把"状态 → 可用快捷键列表"组织起来；
- 事件循环 `main.rs::run` 阻塞在 `crossbeam_channel::select!` 上，只有 spinner ticker 在 `pending > 0` 时才发 tick，**没有空闲计时能力**；
- 绘制顺序是 标签页 → 状态栏 → 弹窗栈，没有独立的非模态覆盖层（overlay）。

因此本特性需要三块新东西：**上下文快捷键目录**、**空闲计时**、**非模态覆盖层**。

## 2. Emacs which-key 调研摘要

which-key 的核心行为（供设计对照）：

| 机制 | which-key 的做法 | 对本项目的启示 |
| --- | --- | --- |
| 触发 | 按下前缀键（prefix key）后，等待 `which-key-idle-delay`（默认 1.0s，可配）弹出；`C-h` 可提前触发（`which-key-show-early-on-C-h`） | 本项目按键是扁平单键（没有 prefix 体系），因此把"前缀等待"换成"全局快捷键 + 全局空闲计时" |
| 展示内容 | 当前 **keymap**（含继承的全局 map）中该前缀下所有可用绑定，按 key 排序分组、列式排布 | 需要一个"当前上下文 → 绑定列表"的映射，且要包含全局键 |
| 非阻塞 | 弹出在 echo area/侧窗，**不改变焦点**；下一次按键正常执行并同时关闭提示（也可配置 `which-key-persist-timeout` 自动消失） | 面板不进 `popups` 模态栈，**当次按键直接放行**；只做展示 |
| 配置 | `which-key-idle-delay`、`which-key-popup-type`、`which-key-max-description-width`、分页 | 延迟/自动隐藏可配置；宽度自适应、超长截断或截断+更多提示 |
| 前缀多级 | 按错前缀时还可列出后续层级 | 本项目无多级键序列，可列为后续扩展（leader key），首期不做 |

结论：需求里的"类似 which-key"在 svnui 里应落地为 —— **上下文敏感的非模态快捷键提示覆盖层**，由 `F1`（候选，见 §11）或空闲计时触发，而不是照搬 Emacs 的 prefix key 状态机。

## 3. 现状分析（代码级）

### 3.1 按键分发链路

```text
main.rs::run
  └─ select_event() 阻塞等待 Input / Async / Tick
       └─ App::handle_input(ev)
            ├─ 弹窗栈非空 → 顶层 Popup::event(ev)               // 模态，吞掉一切
            ├─ fatal_error → 退出
            ├─ 当前标签页 event(ev)                            // Status/Log/Patches/Ignore/Repo
            └─ App 级快捷键（q ? Ctrl+p P Ctrl+x C i 1-5）      // 只有组件未消费时才到达
```

关键点：

- `keys.rs::key_match(ev, KeyAction)` 是唯一的按键语义来源，但它是**单向**的（键 → 动作）；没有任何"动作 → 显示用键名/描述"的反查；
- `all_binding_groups()` 是手写的静态 `Vec<KeyGroup>`，按 "Global / Status tab / Log tab / ... / Popups" 分组，**没有状态条件**，`?` 帮助页直接全量展示；
- 焦点状态：`StatusTab.focus: PaneFocus{Tree,Diff,Commit}`、`LogComponent.focus: LogPane{List,Detail}`、`RepoBrowser.focus: RepoPane{Tree,Preview}`（需确认字段名，见源码）；这些在组件内部，`App` 能读到（字段 `pub` 或同 crate 方法），可以直接用于选上下文；
- 弹窗：`popups/mod.rs::enum Popup` 有 12 个变体，每个弹窗自己处理按键；弹窗打开期间所有标签页交互被阻塞——空闲自动弹出提示在这时只会添乱。

### 3.2 渲染层级

- `App::draw`：`active_tab.draw` → `draw_status_bar`（1 行） → 按栈序绘制 `popups`；
- 状态栏已经常驻一行 `HINTS`（当前标签页的静态提示）＋全局提示；which-key 面板应是**更完整的临时展开版本**，两者可以并存（状态栏常驻，面板短暂覆盖）；
- `ui::popup_area` 提供居中比例矩形，`ui::render_lines` 提供带裁剪的行绘制，`ui::truncate` 注意是**按字符数而非显示宽度**截断（CJK 会算错），面板列宽需用 `unicode_width` 自行处理。

### 3.3 时间/事件循环

- `main.rs::run` 的 `select_event` 只有三个 channel：输入、异步 svn 通知、spinner tick；
- spinner ticker 线程只在 `spinner_active`（`pending > 0`）时每 80ms 发 tick；空闲时 `select!` 会无限期阻塞——**这是好消息**：只要在无提示可显示时不安排唤醒，待机零 CPU 开销；
- crossbeam-channel 0.5 的 `select!` 支持 `default(timeout)` 分支（已在本地 crate 源码确认：`select_macro.rs` 的 `default($timeout:expr)`），也可以在循环里用 `crossbeam_channel::after(duration)` 建一次性 receiver；
- `App::tick()` 目前只推进 spinner 帧。

### 3.4 现有字符串/主题约束（project 约定，必须遵守）

- 新增用户可见文本 → `src/strings.rs`（`TITLE` / `MSG`）；
- 颜色统一走 `src/ui/style.rs` 的 `palette` / `Theme`，组件不得硬编码颜色；面板可复用 `popup_border`、`title_focused`、`text`、`dim`、`info`，无需新增颜色；若确实要新增，需同步 `style.rs` 的语义测试；
- 不引入新 crate（`deny.toml` + 依赖策略）；无 `unsafe`；`clippy --all-targets -- -D warnings`、`fmt --check`、覆盖率 ≥ 80% 是 CI 门禁；
- 测试不能改进程环境变量（edition 2024 下 `env::set_var` 是 unsafe）——配置解析若用环境变量，必须拆出纯函数传参测试。

## 4. 设计目标与非目标

### 4.1 目标（验收口径）

| # | 行为 |
| --- | --- |
| G1 | `F1`（最终键位待定，见 §11）随时切换提示面板显隐；在文本输入框（提交信息、`.svnignore` 编辑器）中也可用 |
| G2 | 连续 `idle_delay` 无用户输入且当前状态允许时，自动显示面板；每个空闲周期只自动显示一次 |
| G3 | 面板内容随上下文变化：5 个标签页、状态页 3 个焦点窗格、日志/仓库焦点窗格、顶层弹窗类型 |
| G4 | 面板**非模态**：任何输入都会先让面板消失，然后**照常执行该输入**（与 which-key 一致）；`F1` 再次按下则只关闭 |
| G5 | 空闲触发的面板在 `hide_delay` 后自动隐藏；手动 `F1` 触发的面板保持到下一次输入 |
| G6 | 弹窗打开、有 svn 操作进行中、文本编辑焦点（提交框 / `.svnignore`）时不自动弹出（但仍可 `F1` 手动查看对应上下文）；终端过小时不绘制 |
| G7 | 终端宽度自适应列数，超长描述截断/换行不越界；小/退化终端（0 尺寸、2x2 等）安全不 panic |
| G8 | 面板文案与键位来自可维护的集中目录；新加 `KeyAction` 时编译期/测试强制补齐描述，不再新增第四份手写列表 |
| G9 | 空闲期间不产生周期性唤醒（`select!` 按需超时），隐藏时零额外绘制成本 |

### 4.2 非目标

- 不做 Emacs 式多级前缀键（leader key）与"按前缀逐步展开"的状态机（可作为后续扩展）；
- 不做面板内滚动/翻页交互（面板短暂展示；放不下的条目折叠为"… ? 查看完整帮助"）；
- 不改现有模态弹窗体系（确认/搜索/选择器仍走 `Popup` 栈）；
- 不重写全部 `key_match` 分发，不要求现有组件改用新的声明式键表（阶段 2 可选）；
- 不引入配置文件系统；不做鼠标点击面板条目执行动作。

## 5. 用户可见行为设计

### 5.1 触发

| 触发 | 行为 |
| --- | --- |
| `F1`（建议，见 §11） | 切换面板：未显示 → 手动显示；已显示（手动）→ 关闭。手动面板不会自动隐藏 |
| 空闲 `idle_delay`（建议默认 5s） | 在允许自动显示的上下文里弹出面板（空闲触发），`hide_delay`（建议默认 5s）后自动隐藏；同一空闲周期（直到下次用户输入）不重复弹出 |
| 任意其他输入（按键 / 粘贴 / resize） | 先隐藏面板，然后事件按原路径处理（**不消费**该键） |
| 异步事件（svn 返回） | 不重置空闲计时（空闲指"用户没动"），但可能改变上下文/资格；若资格从"可显示"变"不可显示"（如错误弹窗弹出）立即隐藏面板 |

### 5.2 自动显示资格（eligible）

空闲自动弹出的必要条件（全部满足）：

| 条件 | 原因 |
| --- | --- |
| `popups.is_empty()` | 模态弹窗自带按键语义，覆盖上去干扰 |
| `fatal_error.is_none()` | 致命错误即将退出 |
| `pending == 0`（无 svn 异步请求 / 写操作进行中） | 状态栏已有 spinner/进度，此时提示无意义且干扰 |
| 不在文本编辑焦点：非 `Tab::Ignore` 且非 `Status(focus == Commit)` | 此时键是文本而不是命令，空闲提示会误导并遮挡提交框 |
| （绘制层）终端内区 ≥ 最小尺寸（如宽 ≥ 40、高 ≥ 12） | 画不下 |

`F1` 手动触发不受"弹窗/编辑焦点"限制（用户主动要看），但需要能给出对应上下文内容；至少支持：编辑焦点上下文（提交框 / `.svnignore` 的少量非文本键）、以及弹窗上下文（阶段安排见 §10）。若某上下文未定义，则显示 Global 组，不显示空面板。

资格状态切换时（例如 `pending` 从 >0 变 0，或异步消息弹窗弹出）要重置空闲基线，避免"操作刚结束就立刻弹面板"或"弹窗上方悬着面板"。

### 5.3 上下文划分（面板内容）

首期建议的上下文（与真实分发一致，**同键在不同上下文含义不同**）：

| 上下文 | 触发条件 | 内容要点 |
| --- | --- | --- |
| `Global` | 所有上下文追加（或面板底部一行） | `1-5` 标签页、`?` 帮助、`i` info、`C` cleanup、`Ctrl+p` finder、`P` patch、`F5/R` 刷新、`q` 退出、`F1` 面板 |
| `StatusTree` | `Tab::Status` 且 `focus == Tree` | 移动、`space` 暂存、`A/U` 全选、`a` add/undo add、`r` revert、`x` conflict、`Enter/d` diff、`b` blame、`t` history、`/` filter、`f` flat、`c` commit、`u` update、`s` switch、`Tab` 焦点、`Esc` 清过滤 |
| `StatusDiff` | `Tab::Status` 且 `focus == Diff` | Diff 查看键：`h/l` 横滚、`w` 只看空白、`f` 整文件、`[` `]` 跳文件、`/ n N` 搜索；由于实际分发会回落到文件树（`status.rs::event`），再附文件树的次要操作（`space` 等），按优先级排在前列 |
| `StatusCommit` | `Tab::Status` 且 `focus == Commit` | `Enter` / `Ctrl+s` 提交、`Tab` 最近提交信息、`Esc` 回到文件树、`Tab/Shift+Tab` 切窗格；提示"正在输入文本，其余按键写入消息" |
| `LogList` | `Tab::Log` 且 `LogPane::List` | `j/k/g/G`、`Enter/d` diff、`space` 标记、`v` info、`p` changed paths、`o` update-to、`/` 搜索、`Tab` 详情、`Esc` 返回状态页 |
| `LogDetail` | `Tab::Log` 且 `LogPane::Detail` | `j/k/PgUp/PgDn` 滚动、`Ctrl+d/u`?（日志详情是否有？以 log.rs 为准）、`Tab` 回列表、`Esc` |
| `Patches` | `Tab::Patches` | `Enter/p` 预览、`a` 应用、`d` 删除、`P` 新建、`F5/R` 刷新、`j/k`、`Esc` |
| `IgnoreEditor` | `Tab::Ignore` | 仅手动：`Ctrl+s` 保存、`F5` 重载、`Esc` 返回；注明其余键为文本输入 |
| `RepoTab` | `Tab::Repo`（Tree/Preview 或按现有 `RepoPane` 拆分） | 展开/折叠、`t` 日志、`Tab` 预览焦点、`F5/R`、`Esc` |
| `Popup(kind)` | 顶层 `Popup` 变体（仅手动 `F1`） | 复用现有 "Popups" 帮助内容的对应子集（Diff/Blame/FileLog/FileFinder → 查看器键；Confirm → `y/n/Esc`；Search/Filter → `Enter/Esc`；Switch → `Enter/↑/↓/Esc`；Msg/Output → `j/k/Esc`；Help → `j/k/q/Esc`） |
| `StatusEditing`（可选动态） | 状态树选区为冲突/未版本化/已暂存等 | 阶段 2：动态置灰/省略不可用项（如非冲突条目隐藏 `x`） |

说明：`StatusDiff` / `StatusTree` 的关系需要在实现时对照 `status.rs::event` 的回落顺序确认，避免把实际不会触发的键列出来。首期可接受"同一组键在焦点窗格不同时排序不同"。

### 5.4 面板外观（草案）

底部居中（贴在状态栏上方）的浮层，宽度自适应（最宽 ~96 列或 `area.width - 2`），高度按条目数与列数（上限约为屏幕一半），带边框与上下文标题：

```text
┌ Which-key · Status · Files ────────────────────────────────────────────────┐
│ space  Stage / unstage          A  Stage all          U  Unstage all       │
│ a      Add / undo add           r  Revert             x  Conflict details  │
│ Enter  Diff / expand dir        b  Blame              t  File history      │
│ /      Filter files             f  Flat view          c  Commit            │
│ u      Update                   s  Switch             C  Clean up          │
│ Tab    Next pane                P  Save patch         F5 Refresh           │
│ ?      Full help                i  Repo info          q  Quit              │
│ F1     Close panel              … ? full help                              │
└────────────────────────────────────────────────────────────────────────────┘
```

- 标题：`TITLE.which_key`（"Which-key"） + 当前上下文名；状态栏仍在面板下方可见全局 `? help / q quit` 等；
- 列式布局：按显示宽度（`unicode_width`，CJK 占 2 列）计算列宽，列数 = `clamp(inner_width / col_width, 1, 4)`；条目按"列优先"填充（Emacs which-key 风格），或行优先（实现更简单，二选一，见 §13）；
- 条目 = 键标签（强调色） + 两个空格 + 简短描述；描述过长按列宽截断补 `…`（或先换行再截断；首期截断更简单）；
- 放不下的条目在最后一行显示 `… ? full help`；完整长描述仍由 `?` 帮助页提供；
- 颜色只用 `Theme` 现有字段（`popup_border` / `title_focused` / `info` / `text` / `dim`），背景用 `Clear` 保证不透底；不新增 palette 语义色；
- 绘制顺序：在状态栏之后、**在弹窗栈之后**（手动 `F1` 可在弹窗打开时显示），保证覆盖在最上层；面板矩形不覆盖状态栏那一行（面板底边在状态栏上方）；
- 退化终端：`area.width == 0 || area.height == 0` 已有全局守卫；面板自身再检查内区尺寸（如宽 < 30 或高 < 6 时不画），任何宽度/高度截断用 `saturating_sub`，配 `draw_with_degenerate_terminal_size_does_not_panic` 同类测试。

### 5.5 与现有提示的关系

- 状态栏 `HINTS` 保留（常驻、精简）；which-key 面板是"当前焦点的完整速查表"；`?` 仍打开完整帮助页（长描述、分组）；
- 面板 footer 提示 `?` 看完整帮助，帮助页可增加 `F1` 说明；
- 未来可让状态栏 `HINTS` 从同一份 hint 目录派生（取前 N 条），消除漂移（阶段 2）。

## 6. 架构设计

### 6.1 新模块：`src/components/which_key.rs`

职责：**状态机 + 计时 + 渲染**（不拦截按键；按键路由在 `App::handle_input`）。

```rust
pub enum Trigger { Idle, Manual }

pub struct WhichKeyState {
    visible: bool,
    trigger: Option<Trigger>,
    /// 最近一次用户输入/资格变化的时间
    last_input: Instant,
    /// 本次空闲周期是否已自动弹出过
    shown_this_cycle: bool,
    visible_since: Option<Instant>,
}

impl WhichKeyState {
    pub fn on_input(&mut self, now: Instant);             // 隐藏 + last_input=now + shown_this_cycle=false
    pub fn toggle_manual(&mut self, now: Instant);        // F1：显示(Manual)/关闭
    pub fn sync_eligibility(&mut self, now: Instant, eligible: bool); // 见 §7.3
    pub fn on_timeout(&mut self, now: Instant, eligible: bool);       // 到期显示/隐藏
    pub fn next_wakeup(&self, now: Instant, eligible: bool) -> Option<Duration>; // 下次需要醒来处理计时器的时间
    pub fn is_visible(&self) -> bool;
}
```

- 所有方法接收显式 `now: Instant`，测试用 `Instant::now() + Duration` 构造时间轴，不 sleep、不依赖真实时钟；
- 配置常量（或由 CLI 传入）：`idle_delay`（默认 5s，0 = 禁用空闲自动弹出）、`hide_delay`（默认 5s，仅空闲触发）、启动后是否立即计时（建议从启动即开始，但 `pending > 0` 会抑制，启动加载期间不会弹）。

渲染入口（放在同模块或 `ui`）：

```rust
pub fn draw_which_key(
    f: &mut Frame,
    area: Rect,           // 整屏区域（内部自行扣除状态栏）
    theme: &Theme,
    context: HintContext,
    hints: &[HintGroup],  // 由 keys.rs 提供
);
```

`HintGroup { title: &'static str, hints: Vec<KeyHint> }`；App 在 `draw` 末尾调用，不进入 `Vec<Popup>` 栈（否则会吞键）。

### 6.2 键位目录：扩展 `src/keys.rs`

核心问题：`all_binding_groups()` 是静态全量帮助表，**描述长、无状态**，不适合直接当面板内容；但也不该再手写一份平行的短描述列表（漂移）。推荐：

- 新增"短描述 + 上下文"的声明表，与现有帮助表**共享键标签与动作语义**：

```rust
pub enum HintContext {
    Global,
    StatusTree, StatusDiff, StatusCommit,
    LogList, LogDetail,
    Patches, IgnoreEditor,
    RepoTab, // 需要的话拆 RepoTree / RepoPreview
    PopupDiff, PopupBlame, PopupFileLog, PopupFileFinder,
    PopupConfirm, PopupMsgOutput, PopupSwitch, PopupSearch, PopupHelp,
}

pub struct KeyHint {
    pub keys: &'static str,     // 展示用，如 "space" / "A" / "Enter / d" / "Ctrl+s"
    pub short: &'static str,    // 面板用短标签，如 "Stage / unstage"
}

pub fn context_hints(ctx: HintContext) -> &'static [KeyHint];
```

- **编译期防遗漏**：给 `KeyAction` 增一个穷尽 `match` 的 `pub fn action_label(action: KeyAction) -> &'static str`（或 `key_label`），新加变体不改就编译失败；`KeyHint` 可由 `(KeyAction, short)` 构造，键标签从 `action_label` 取（多键组合的展示在 label 里统一维护，如 `MoveDown => "j / ↓"`）。这样至少保证"每个动作有键名"，再配现有 `key_match` 单测。
- `all_binding_groups()`（帮助页）与 `context_hints()`（面板）**首期可共存**：帮助继续用原长描述，面板用短描述；但两者都引用同一份 `action_label` 键名。第二期可把帮助分组从上下文表派生（合并去重 + 长描述），并把状态栏 `HINTS` 也派生，彻底单源。
- 测试：每个 `HintContext` 至少有一条；每条 `short`/`keys` 非空；`action_label` 覆盖全部 `KeyAction`（穷尽 match 天然保证）；查询"每个面板展示的键在当前 `key_match` 中确实匹配某动作"（能解析的简单标签做抽样断言，复杂组合标签至少人审）。

### 6.3 事件循环与空闲计时（`src/main.rs`）

现状 `select_event` 无限期阻塞。改为带超时：

```rust
enum QueueEvent { Input(Event), Async(AsyncSvnNotification), Tick, Idle }

fn select_event(..., timeout: Option<Duration>) -> Result<QueueEvent, String> {
    // crossbeam select! 的 default(timeout) 分支；timeout=None 时用 default（立即）轮询不合适，
    // 因此 None 走不带 default 的阻塞 select（分支穷尽），Some(d) 走 default(d) => QueueEvent::Idle
}
```

主循环每轮：

```rust
loop {
    spinner_active.store(app.pending > 0, Ordering::Relaxed);
    let timeout = app.next_idle_wakeup();           // 面板/空闲状态机给出，隐藏且无计划时 None
    let ev = select_event(rx_input, rx_async, rx_tick, timeout)?;
    match ev {
        Input(e) => { app.handle_input(&e)?; ... }
        Async(n) => { app.handle_async(n); ... }
        Tick     => app.tick(),
        Idle     => app.on_idle(Instant::now()),     // 只推进 which-key 状态机，不画 spinner
    }
    ...
    terminal.draw(...)
}
```

- 选择 `default(timeout)` 而不是常驻 250ms ticker：隐藏面板时 `next_wakeup` 返回 `None`，主循环恢复无限阻塞，**真正的零空闲唤醒**；
- 备选：`crossbeam_channel::after(dedup)` 建一次性 receiver 放进 `select!`（每次创建小对象，行为等价）；
- `App::tick()` 保持只推进 spinner，避免 idle 与 spinner 混在一起；`App::on_idle(now)` 只调 `which_key.on_timeout(now, eligible)`；`next_idle_wakeup` 由 `WhichKeyState::next_wakeup(Instant::now(), eligible)` 得到；
- 注意：`select!` 的 `default(timeout)` 在超时后返回 `QueueEvent::Idle`，此时不重新执行超时前的 channel 操作，符合预期；
- 测试：`select_event` 传入 `Some(short)` 验证超时返回 `Idle`；`run()` 集成测试（已有 TestBackend 驱动）注入输入验证面板显隐，不依赖真实 sleep（或使用足够短的 delay）。

### 6.4 App 集成（`src/app.rs`）

1. **状态字段**：`which_key: WhichKeyState`、`idle_delay: Duration`（来自 CLI，默认 5s）、`which_key_auto_hide: Duration`（默认 5s，常量或配置）。
2. **`handle_input` 顶部**（在弹窗分发之前）：
   ```rust
   let now = Instant::now();
   self.which_key.on_input(now);            // 任何输入先隐藏面板并刷新空闲基线
   // fatal_error 检查保持原逻辑
   if let Event::Key(k) = ev && key_match(k, KeyAction::ToggleWhichKey) {
       self.which_key.toggle_manual(now);   // F1 全局拦截：弹窗/编辑器里也能用
       return Ok(());
   }
   ```
   之后按原顺序：弹窗 → 标签页 → App 级快捷键。由于 `on_input` 只隐藏面板、不消费事件，下一次按键照常执行（满足 G4）。
   - `Event::Paste` / `Event::Resize` 也算输入（隐藏面板、重置基线）；不触发手动切换。
   - 注意 `?` 在提交框/`.svnignore` 是文本字符，不能被全局拦截；`F1` 在 `tui-textarea` 默认不绑定，且我们拦截在组件之前，无论焦点是否在 textarea 都生效。
3. **`handle_input`/`handle_async`/`handle_queue_events` 末尾**：调用 `self.sync_which_key(now)` 计算 `eligible` 并 `which_key.sync_eligibility(now, eligible)`；`eligible` 字段实现：
   ```rust
   fn which_key_eligible(&self) -> bool {
       self.popups.is_empty()
           && self.fatal_error.is_none()
           && self.pending == 0
           && !(self.active_tab == Tab::Ignore
                || (self.active_tab == Tab::Status && self.status.focus == PaneFocus::Commit))
   }
   ```
   - `pending` 包含只读 svn 请求（status/log/diff 预览），它们进行中也不自动弹，避免启动/刷新瞬间闪烁；
   - 资格 false→true：`last_input = now`（避免操作结束瞬间弹）；true→false：隐藏面板并重置 `shown_this_cycle`。
4. **`next_idle_wakeup()` / `on_idle(now)`**：封装 `WhichKeyState::next_wakeup` / `on_timeout`，`eligible` 由 `which_key_eligible()` 给出；若 `idle_delay == 0` → 永远 `None`（空闲触发禁用，但 `F1` 仍可用）。
5. **上下文解析**：`fn which_key_context(&self) -> HintContext`（`&self`，仅读状态）：
   ```text
   popups.last() → 映射到 Popup* 上下文
   active_tab:
     Status  → match status.focus { Tree => StatusTree, Diff => StatusDiff, Commit => StatusCommit }
     Log     → match log.focus { List => LogList, Detail => LogDetail }
     Patches → Patches
     Ignore  → IgnoreEditor
     Repo    → RepoTab（或按 repo.focus 细分）
   ```
   另外可附加动态条目（阶段 2）：`pending_mutations > 0 && operation 可取消` → 追加 `Ctrl+x Cancel`；选区是冲突 → `x` 排前/高亮；选中未版本化 → `a` 高亮等。
6. **`draw`**：在弹窗绘制之后：
   ```rust
   if self.which_key.is_visible() && self.which_key_eligible() {
       let ctx = self.which_key_context();
       which_key::draw_which_key(f, area, &self.ctx.theme, ctx, &hints_for(ctx));
   }
   ```
   （手动 `F1` 在弹窗打开时也应显示，因此 `is_visible` 的资格判断要区分 Trigger：Idle 需 `eligible`，Manual 只需尺寸；弹窗上下文由 `which_key_context` 取顶层 Popup。）
7. **初始化**：`App::new` 中 `WhichKeyState::new(Instant::now())`（或 `start()` 时重置基线）；CLI 解析加入 `--which-key-delay <seconds>`（见 §7.4）。

### 6.5 数据流

```text
用户输入 ──> main select ──> App::handle_input
                                   ├─ which_key.on_input(now) → 隐藏面板
                                   ├─ F1? → toggle_manual，return
                                   └─ 原分发路径（弹窗/标签页/App 键）
Async 通知 ─> App::handle_async ─> … ─> sync_which_key(now)（资格变化重算基线/隐藏）
超时 ─────> QueueEvent::Idle ─> App::on_idle(now) → which_key.on_timeout → visible 变化
每轮循环末尾 App::draw：标签页 → 状态栏 → 弹窗 → (visible && 资格) which-key 覆盖层
```

## 7. 关键细节与取舍

### 7.1 空闲判定

- **只由用户输入重置**：Key（Press/Repeat；Release 已在 main 过滤）、Paste、Resize、Mouse（若有）。异步通知和 spinner tick 不算；这符合"多久没有操作"的直觉；
- 空闲自动弹出**每个空闲周期一次**：弹出→自动消失后，若用户仍不操作，不再反复弹（`shown_this_cycle` 直到下次输入才复位）；
- 资格变为 false（如弹窗出现、开始 svn 操作）时隐藏并重置基线；资格恢复时把基线重置为 `now`，保证不会立刻"补弹"；
- 面板显示期间发生异步状态变化导致当前上下文变化（如后台刷新导致状态树变化）——直接等下一次绘制用新上下文渲染即可（`&self` 解析是实时的），无需额外事件。

### 7.2 触发键位候选

| 候选 | 优点 | 缺点/冲突 |
| --- | --- | --- |
| **`F1`**（推荐） | 全局空闲、在所有组件/弹窗/textarea 中都不冲突；约定俗成的"帮助/菜单"键；`KeyCode::F(1)` 跨平台可靠 | Mac 笔记本需 Fn+F1；部分终端模拟器可能截获 F1（少见，crossterm 收不到就无效） |
| `Ctrl+k` | 好按 | `tui-textarea` / 终端的行编辑可能占用；需要确认 `Commit`/`Ignore` 的消费顺序；在弹窗输入里可能被拦截 |
| `Ctrl+g` | Emacs 键盘退出语义 | 部分终端/readline 习惯；与用户预期"取消"混淆 |
| `?`（改造现有 Help） | 零新键 | 提交框与 `.svnignore` 中输入 `?` 是文本；会改变现有全量帮助行为，帮助长描述不适合做面板短内容；可能破坏现有 demo/README 截图脚本（`help.demo`） |
| `Space` 作为 leader | 最接近 Emacs which-key（前缀触发） | `space` 目前是暂存/标记键，冲突严重；需要重做按键体系，不在首期范围 |

建议：`F1` 专用于 which-key 面板，`?` 保留全量帮助；两者通过面板 footer 互相指引。若用户对 F1 有偏好可改，只需换 `KeyAction::ToggleWhichKey` 的匹配分支。

### 7.3 计时参数默认值

| 参数 | 建议默认 | 理由 |
| --- | --- | --- |
| `idle_delay` | **5 秒** | Emacs which-key 默认 1s 是"按下前缀后"的延迟，不能直接照搬；svnui 用户经常停下来读 diff/log，太短（1-2s）会频繁遮挡阅读，5s 更接近"人真的停下来了" |
| `hide_delay`（Idle 触发） | **5 秒** | 不打断，但也不会永久盖住界面；手动 F1 不自动隐藏 |
| 最小终端 | 宽 ≥ 40、高 ≥ 12（面板自身最小绘制条件） | 小窗口时宁可不用，不挤压内容；退化尺寸已有全局保护 |
| 空闲自动显示开关 | 默认开启；`--which-key-delay 0` 可禁用它（F1 仍可用） | 满足需求且给用户逃生口 |

实现时把 `idle_delay`/`hide_delay` 做成 `Duration` 常量 + `CliArgs` 可覆盖；测试用短 Duration 直接调用状态机方法，不 sleep。

### 7.4 配置方式

- 首期建议：`CliArgs` 增加 `--which-key-delay <SECONDS>`（f64 或 ms 整数，默认 5；0 禁用空闲触发），解析仍是纯函数、补 `parse_args` 单测；`USAGE` 与 README 同步；
- 环境变量（如 `SVNUI_WHICH_KEY_DELAY`）可作为备选，但要像 `patch_dir` 一样拆出 `resolve_*` 纯函数（测试不得 `set_var`）；首期不做。
- 不做配置文件（项目现阶段没有配置系统）。

### 7.5 性能

| 场景 | 开销 |
| --- | --- |
| 面板隐藏且无计划唤醒 | `select!` 阻塞，0 CPU（与现状相同） |
| 面板隐藏、计时中 | 每空闲周期仅 1 次超时唤醒（`default(timeout)`），不是周期性 tick |
| 输入事件 | 额外 O(1) 状态更新（几个字段） |
| 绘制 | 仅面板可见时生成少量行（O(条目数)，约 10–30 条）；隐藏时无分配 |
| 内存 | `WhichKeyState` 数个字段；提示表为 `&'static` 常量 |

### 7.6 与写操作/退出/弹窗的交互

- 有写操作进行中（`pending_mutations > 0`）自动弹出被 `pending > 0` 抑制；`q` 在 `pending_mutations > 0` 时仍提示"操作进行中"（不变）；
- `F1` 在 confirm 弹窗打开时显示 Confirm 上下文（`y / n / Esc`），再按 `y` 会先隐藏面板并把 `y` 交给弹窗（不吞键）——顺序由 `handle_input` 顶部逻辑保证；
- `?` 在面板可见时：`on_input` 先隐藏面板，再把 `?` 交给正常流程打开 Help（符合"任意键放行"）。

## 8. 测试策略

| 层次 | 覆盖点 |
| --- | --- |
| `components::which_key` 状态机 | 无输入到 `idle_delay` 自动显示；输入重置计时并隐藏；同周期不重复弹出；`hide_delay` 自动隐藏；手动 toggle 不自动隐藏；`sync_eligibility` false→true 重置基线、true→false 隐藏；`next_wakeup` 计算（None / 剩余空闲 / 剩余隐藏时间）；`idle_delay=0` 永不自动弹 |
| `components::which_key` 渲染 | 每个 `HintContext` 有内容；TestBackend 下检查标题/键/描述可见；窄终端列数退化；超长描述截断不越界；CJK 宽度对齐；0 尺寸/极小尺寸不 panic；颜色取自 `Theme`（取样断言可选） |
| `keys` | `action_label` 穷尽 match（编译期）；每个上下文非空；键/短描述非空；现有 `help_lists_current_features` 保持通过；可选：抽样把简单键标签转 KeyEvent 后断言 `key_match` 命中对应 `KeyAction` |
| `app` | `handle_input` 顶部：面板可见时按业务键→面板隐藏且动作仍执行；`F1` toggle 且不被弹窗/提交框拦截；`pending>0`/弹窗/编辑焦点下不自动弹；资格变化不立即弹；`draw` 在弹窗上层绘制（取样缓冲）；`which_key_context` 各 tab/focus/popup 映射；`--which-key-delay` 解析（0、非法值、默认） |
| `main` | `select_event` 带超时返回 `Idle`；`run()` 循环中 Idle 事件驱动状态机（不依赖真实长 sleep） |
| 既有门禁 | `cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets`、`cargo llvm-cov --fail-under-lines 80`；新增代码需被测试覆盖到 ≥ 80% 总门禁 |

注：状态机单测用 `Instant::now()` + `Duration` 构造显式时间点（`Instant` 支持加法），不 sleep、不 mock 全局时钟；`App` 集成测试里可以注入短 delay，或直接调用 `on_idle(now)`/`sync_which_key` 公开方法。

## 9. 分阶段实施建议

### 阶段 1（MVP，满足 G1–G9 的最小闭环）

1. `keys.rs`：新增 `HintContext`、`KeyHint`、`context_hints()`、`action_label()`（穷尽 match），以及 `KeyAction::ToggleWhichKey`（`F1`）；`all_binding_groups()` 暂保持不动（仅补 `F1` 帮助条目）。
2. `components/which_key.rs`：`WhichKeyState` + 计时/资格逻辑 + `draw_which_key`（列式布局、截断、边框、上下文标题）；`strings.rs` 加标题/文案常量。
3. `main.rs`：`select_event` 支持 timeout、`QueueEvent::Idle`、主循环按 `app.next_idle_wakeup()` 驱动。
4. `app.rs`：字段与初始化、`handle_input` 顶部活动记录 + F1 拦截 + 末尾资格同步、`handle_async` 后同步、`draw` 末尾绘制、`which_key_context()` 覆盖 5 个标签页 + 状态 3 焦点 + 日志 2 焦点 + 仓库、弹窗映射首期覆盖 Confirm/Msg/Output/Search/Filter/Switch/Diff/Blame/FileLog/FileFinder/Help（复用现有 Popups 描述的子集）。
5. CLI：`--which-key-delay` 解析与 `USAGE`；README/README_EN 快捷键表补 `F1`。
6. 测试与门禁全绿；覆盖率达标。

### 阶段 2（可选增强）

- 动态可用性：`Hint { action, short, when: fn(&HintSnapshot) -> bool }`，在状态树选区无冲突时省略 `x`、无暂存时省略 `U` 等；
- 帮助页与状态栏 `HINTS` 改为从同一 hint 目录派生（单源）；
- 弹窗上下文细化（FileHistory 分页/搜索焦点、Diff 搜索输入模式等）；
- 可选的 leader key（如 `,` 或可配置）体验：按 leader 后显示一级面板，再按第二键执行——需另立设计，不与本期 `F1` 冲突；
- 面板内分页/滚动（`n/p`）或高亮用户最近按过的键。

## 10. 备选方案与取舍

| 方案 | 结论 | 原因 |
| --- | --- | --- |
| 把 which-key 面板放进 `Vec<Popup>` 栈 | 不采用 | 弹窗是模态的，会吞掉下一次按键；用户需要按两次才能执行操作（`on_input` 的"先隐藏再放行"也做不到）；并且 `Popup::rect` 居中比例矩形不适合底部提示条 |
| 直接复用 `all_binding_groups()` 静态内容 | 仅作过渡 | 内容不随标签页/焦点/弹窗变化，描述过长；且它和真实 `key_match` 已经可能漂移；但可作为首期文案来源与兜底 |
| 新建一份静态面板文案，不管帮助页 | 不采用（仅短期可接受） | 会变成第四份需要同步的列表；用 `KeyAction` 穷尽 label + 上下文表缓解，阶段 2 合并 |
| 常驻 250ms ticker 检查空闲 | 不采用 | 每次唤醒都空转；`select!` 的 `default(timeout)`/`after` 按需唤醒，隐藏时零唤醒 |
| 把面板做成模态帮助页的缩小版 | 不采用 | 全量帮助 `?` 已有且内容详尽；本需求核心是"此刻可用 + 快捷触发/空闲弹出"，必须非模态、上下文敏感 |
| 环境变量配置延迟 | 备选 | 项目已有 `SVNUI_PATCH_DIR` 先例，但 CLI 更直观且 `parse_args` 已是纯函数；环境变量需拆纯函数且不方便在 demo 脚本里展示 |
| `?` 改为触发面板 | 备选 | `?` 在文本输入中是字符，全局不可用；改变用户已有行为；保留完整帮助入口更清晰 |
| 面板底部覆盖 vs 顶部覆盖 | 底部（状态栏上方） | 与 which-key echo area 习惯一致，状态栏仍可见；会临时盖住状态页底部提交框，但空闲自动弹出在提交焦点下被抑制，手动 F1 场景可接受 |
| 列优先 vs 行优先填充 | 列优先（接近 which-key），或首期行优先 | 列优先阅读顺序与 Emacs 一致；行优先实现更简单、在列数变化时序号更直观；两者渲染成本相同，建议列优先并在窄屏退化为单列 |

## 11. 风险与开放问题（需要确认）

1. **触发键位**：推荐 `F1`（`?` 保留完整帮助）。是否接受？或希望用 `Ctrl+k` / 其他键？
2. **空闲延迟默认值**：建议 5s 自动弹出 + 5s 自动隐藏，且默认开启；是否觉得读 diff 时仍会干扰？可以改为默认 8–10s 或默认关闭（仅 F1 手动）。
3. **空闲自动显示的抑制范围**：是否同意在 `pending > 0`（包括后台 status/log/diff 请求）、文本编辑焦点、任意弹窗打开时都不自动弹？（`F1` 手动始终可看）
4. **面板首期覆盖范围**：标签页 + 焦点窗格 + 全局键 + 弹窗（手动）是否足够？动态"只显示当前条目可用的操作"（如非冲突条目隐藏 `x`）是否要进首期？
5. **配置形式**：首期只加 `--which-key-delay` 是否合适？是否需要环境变量或配置文件？
6. **布局偏好**：底部覆盖（推荐）还是顶部/居中？单列还是多列？

## 12. 参考

- Emacs which-key 行为与默认参数：`which-key-idle-delay`、`which-key-show-early-on-C-h`、`which-key-persist-timeout`、`which-key-popup-type`、`which-key-max-description-width`（Emacs which-key 文档/源码）
- 项目内相关位置：
  - 按键定义与帮助表：`src/keys.rs`（`KeyAction`、`key_match`、`all_binding_groups`）
  - 输入分发：`src/app.rs::handle_input`、`App::draw`、`App::handle_async`、`App::tick`
  - 事件循环：`src/main.rs::run`、`select_event`、spinner ticker
  - 焦点状态：`src/status.rs::PaneFocus`、`src/components/log.rs::LogPane`、`src/components/repo.rs::RepoPane`
  - 弹窗枚举与布局：`src/popups/mod.rs`
  - 绘制辅助：`src/ui/mod.rs`（`popup_area`、`render_lines`、`truncate`）
  - 主题与配色约定：`src/ui/style.rs`；文案规范：`src/strings.rs`、`agent.md`
  - 已有帮助弹窗：`src/components/help.rs`
  - 状态栏提示：`src/status.rs::HINTS`、`src/components/{log,patches,ignore_editor,repo}.rs::HINTS`
