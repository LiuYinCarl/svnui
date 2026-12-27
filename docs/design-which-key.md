# Which-key 快捷键提示面板 设计调研

> 状态：已实现（§0 决策全部落地；实现与本文档的差异已合并到 §4.2/§5/§10）
>
> 涉及模块：`src/keys.rs`、`src/app.rs`、新增 `src/components/which_key.rs`、`src/popups/mod.rs`、`src/strings.rs`、README/帮助文案
>
> 面向读者：维护者、后续实现该特性的贡献者

---

## 0. 已确认的设计决策

| # | 决策 |
| --- | --- |
| D1 | 触发键用 **`Ctrl+h`**（不用 F1）；`?` 保留完整帮助页 |
| D2 | **不做空闲计时、不自动弹出**：本项目大部分是单键操作，不需要 which-key 的 prefix/idle 机制；面板完全由快捷键触发 |
| D3 | 面板**非模态**：任意其他按键先让面板消失，然后照常执行该输入；再按 `Ctrl+h` 关闭 |
| D4 | **轻量动态过滤**：上下文仍是静态条目表，但每条带保守的可用条件（`HintState` + `HintWhen`），绘制时隐藏明确不可用的操作（如非冲突条目不给 `x`、空日志页不给导航键）；不重写按键分发，**Global 组压缩成紧凑流式行（随宽度自动换行）** |
| D5 | **不引入**环境变量、配置文件、CLI 参数；只有快捷键入口 |
| D6 | 面板位置：**底部、状态栏上方** |

由此，本特性不需要改 `src/main.rs` 的事件循环（无计时器、无 `select!` 超时、无新事件类型）；改动集中在 `keys.rs`、新增渲染/状态模块与 `app.rs`。

## 1. 背景与需求

目标：实现类似 Emacs **which-key** 的快捷键提示机制，让用户不必背诵全部快捷键：

1. 按 `Ctrl+h` 弹出面板，列出**当前上下文**可用的操作；
2. 面板内容随标签页、焦点窗格、顶层弹窗变化；
3. 非阻塞：面板只是提示层，不能像模态弹窗那样吞掉下一次按键，也不能打断正在进行的输入；
4. 再次按 `Ctrl+h` 或按任意其他键后，面板消失。

与 Emacs which-key 的关系：which-key 的典型触发是"按下前缀键后等待 `idle-delay`（默认 1.0s）自动弹出，下一次按键同时关闭并执行"。svnui 的按键是扁平单键（没有 prefix 体系），且用户明确不需要空闲自动弹出，因此这里只保留 **"手动快捷键弹出 + 上下文敏感 + 非模态放行下一次按键"** 这一部分体验。

现状（调研结论）：

- 快捷键集中在 `src/keys.rs`：`KeyAction` + `key_match()` 负责"键 → 动作"匹配，`all_binding_groups()` 维护一份**静态**的帮助列表（`?` 弹窗使用）；
- 每个标签页各自手写一行状态栏提示 `HINTS`（`status.rs` / `log.rs` / `patches.rs` / `ignore_editor.rs` / `repo.rs`），与帮助列表、与 `key_match` 三处各自维护，**已经存在漂移风险**；
- 没有"当前上下文 → 可用快捷键列表"的结构；
- 绘制顺序是 标签页 → 状态栏 → 弹窗栈，没有独立的非模态覆盖层（overlay）；
- `App::handle_input` 的顺序是：弹窗栈 → `fatal_error` 检查 → 当前标签页 → App 级快捷键；全局拦截需要放在最前面，才能在弹窗/文本编辑器中生效。

## 2. 现状分析（代码级）

### 2.1 按键分发链路

```text
main.rs::run
  └─ select_event() 阻塞等待 Input / Async / Tick
       └─ App::handle_input(ev)
            ├─ 弹窗栈非空 → 顶层 Popup::event(ev)               // 模态，吞掉一切
            ├─ fatal_error → 退出
            ├─ 当前标签页 event(ev)                            // Status/Log/Patches/Ignore/Repo
            └─ App 级快捷键（q ? Ctrl+p P Ctrl+x C i 1-5）      // 只有组件未消费时才到达
```

- `keys.rs::key_match(ev, KeyAction)` 是唯一的按键语义来源，但它是**单向**的（键 → 动作），没有"动作 → 显示用键名/描述"的反查；
- `all_binding_groups()` 是手写的静态 `Vec<KeyGroup>`，没有状态条件，`?` 帮助页直接全量展示；
- 焦点状态：`StatusTab.focus: PaneFocus{Tree,Diff,Commit}`、`LogComponent.focus: LogPane{List,Detail}`、`RepoBrowser.focus: RepoPane{Tree,Preview}`（字段在组件内，`App` 可直接读取），可作为上下文依据；
- 弹窗：`popups/mod.rs::enum Popup` 有 12 个变体，每个弹窗自己处理按键；弹窗打开期间所有标签页交互被阻塞。

### 2.2 渲染层级

- `App::draw`：`active_tab.draw` → `draw_status_bar`（1 行） → 按栈序绘制 `popups`；
- 状态栏已经常驻一行 `HINTS`（当前标签页静态提示）＋全局提示；which-key 面板是它的临时展开版，状态栏保留在面板下方可见；
- `ui::render_lines` 提供带裁剪的行绘制；注意 `ui::truncate` 按**字符数而非显示宽度**截断（CJK 会算错），面板列宽需用 `unicode_width` 自行处理。

### 2.3 键盘事件解析（针对 Ctrl+h 的调研）

crossterm 0.29 的 Unix 解析（`crossterm/src/event/sys/unix/parse.rs`）：

- 字节 `0x01..=0x1A` 解析为 `KeyCode::Char(字母)` + `KeyModifiers::CONTROL`（`c - 0x1 + 'a'`），因此 `0x08` = `Ctrl+h`；
- 字节 `0x7F` 解析为 `KeyCode::Backspace`；
- 应用目前**没有**启用 Kitty 键盘增强协议（未 `PushKeyboardEnhancementFlags`），所以依赖终端默认发送的字节。

结论：现代终端默认 Backspace 发 `0x7F`、Ctrl+h 发 `0x08` 时，`Ctrl+h` 可被可靠识别为 `Char('h')+CONTROL`。注意事项：

- 少数终端或终端配置把 Backspace 设为发送 `0x08`（即"Delete sends Control-H"），此时按 Backspace 会被识别成 `Ctrl+h` 而误触发面板；
- `tui-textarea` 默认把 `Ctrl+h` 绑定为 `delete_char`（与 Backspace 相同，见 `tui-textarea-2/src/textarea.rs` 的键表）。当前提交框 `commit.rs` 会忽略带 CONTROL 的字符（`Ctrl+h` 落到 App 级、当前无效果），但 `.svnignore` 编辑器会把 `Ctrl+h` 传给 textarea 删除字符。若在 `App::handle_input` **最顶部**拦截 `Ctrl+h`，两处文本输入都会改为打开面板——即 `.svnignore` 编辑器里失去 `Ctrl+h` 退格（普通 Backspace 仍可用）；
- 这两点属于可接受的取舍，且换键只需改 `key_match` 的一个分支（见 §10 备选方案）。

### 2.4 现有字符串/主题约束（项目约定，必须遵守）

- 新增用户可见文本 → `src/strings.rs`（`TITLE` / `MSG`）；
- 颜色统一走 `src/ui/style.rs` 的 `palette` / `Theme`，组件不得硬编码颜色；面板可复用 `popup_border`、`title_focused`、`text`、`dim`、`info`，无需新增颜色；
- 不引入新 crate（`deny.toml` + 依赖策略）；无 `unsafe`；`clippy --all-targets -- -D warnings`、`fmt --check`、覆盖率 ≥ 80% 是 CI 门禁。

## 3. 设计目标与非目标

### 3.1 目标（验收口径）

| # | 行为 |
| --- | --- |
| G1 | `Ctrl+h` 在任何界面状态下切换提示面板显隐（标签页、提交框、`.svnignore` 编辑器、各类弹窗内都可用） |
| G2 | 面板内容随上下文变化：5 个标签页、状态页 3 个焦点窗格、日志/仓库焦点窗格、顶层弹窗类型、全局键 |
| G3 | 面板**非模态**：面板可见时按任意其他键，先隐藏面板，然后该键**照常执行**；再按 `Ctrl+h` 只关闭面板，不触发别的动作 |
| G4 | 面板没有自动隐藏计时器；只有下一次输入（或 `Ctrl+h`）才关闭 |
| G5 | 终端宽度自适应列数，超长描述截断/换行不越界；小/退化终端（0 尺寸、极小尺寸）安全不 panic |
| G6 | 面板文案与键位集中维护；新加 `KeyAction` 时编译期/测试强制补齐描述，不新增又一份需要人工同步的列表 |
| G7 | 改动不触碰事件循环/异步层；隐藏面板时零额外开销 |

### 3.2 非目标

- 不做空闲自动弹出、不设定时自动隐藏、不做启动提示；
- 不做多级前缀键（leader key）与"按前缀逐步展开"的状态机；
- 不做面板内滚动/翻页交互（放不下的条目折叠为"… ? 查看完整帮助"）；
- 不做逐操作的精确可用性穷举（采用保守谓词，宁可多显示一条也不隐藏仍可用的键）；
- 不改现有模态弹窗体系（确认/搜索/选择器仍走 `Popup` 栈）；
- 不重写 `key_match` 分发，不要求现有组件改用新的声明式键表；
- 不引入配置文件、环境变量或 CLI 参数。

## 4. 用户可见行为设计

### 4.1 触发与关闭

| 输入 | 行为 |
| --- | --- |
| `Ctrl+h`（面板隐藏时） | 打开面板，展示当前上下文条目 |
| `Ctrl+h`（面板已显示时） | 关闭面板（toggle）；该次按键被消费，不触发其他动作 |
| 任意其他键 / 粘贴 / resize 等输入 | 先隐藏面板，然后事件按原路径处理（**不消费**该键，与 which-key 一致） |
| 异步事件（svn 返回） | 不主动关闭面板（没有自动显隐）；面板每次重绘按当前上下文渲染（上下文可能已变） |
| `?` | 先隐藏面板，再按原逻辑打开完整帮助页 |

`Ctrl+h` 必须在 `App::handle_input` 最顶部拦截（在弹窗栈与标签页分发之前），否则在弹窗、提交框、`.svnignore` 编辑器中到不了面板逻辑。

### 4.2 上下文划分（面板内容）

首期建议的上下文（与真实分发一致，**同键在不同上下文含义不同**）：

| 上下文 | 触发条件 | 内容要点 |
| --- | --- | --- |
| `Global`（尾部 `HintGroup`） | 仅 7 个标签页上下文追加并与上下文条目用 `Global` 小标题分隔；文本输入（`StatusCommit`/`IgnoreEditor`）与全部弹窗不追加 | `1-5` 标签页、`?` help、`i` info、`C` cleanup、`Ctrl+p` finder、`P` patch、`F5/R` 刷新、`q` 退出；`Ctrl+x` 仅在可取消操作运行时列出 |
| `StatusTree` | `Tab::Status` 且 `focus == Tree` | 移动、`space` 暂存、`A/U` 全选、`a` add/undo add、`r` revert、`x` conflict、`Enter/d` diff、`b` blame、`t` history、`/` filter、`f` flat、`c` commit、`u` update、`s` switch、`Tab` 焦点、`Esc` 清过滤 |
| `StatusDiff` | `Tab::Status` 且 `focus == Diff` | Diff 查看键：`h/l` 横滚、`w` 只看空白、`f` 整文件（选中目录时为 `Flat view`；状态页预览是单文件且禁用文本搜索，故不列 `[ ]` 与 `/ n N`）；由于实际分发会回落到文件树（`status.rs::event`），再附文件树的次要操作（`space`/`A`/`U`/`Esc` 等） |
| `StatusCommit` | `Tab::Status` 且 `focus == Commit` | `Enter` / `Ctrl+s` 提交、`Tab` 最近提交信息、`Esc` 回到文件树、方向键/Home/End/Backspace 编辑；提示"正在输入文本，其余按键写入消息" |
| `CommitHistory` | `Tab::Status` 且 `focus == Commit` 且最近消息选择器打开 | `↑/↓/Tab` 选择、`Enter` 回填消息、`Esc` 关闭选择器（模态子状态，不带 Global 组） |
| `LogList` | `Tab::Log` 且 `LogPane::List` | `j/k/g/G`、`Enter/d` diff、`space` 标记、`v` info、`p` changed paths、`o` update-to、`/` 搜索、`Tab` 详情、`Esc` 返回状态页 |
| `LogDetail` | `Tab::Log` 且 `LogPane::Detail` | `j/k/PgUp/PgDn` 滚动、`Tab` 回列表、`Esc`（以 `log.rs` 实际绑定为准） |
| `Patches` | `Tab::Patches` | `Enter/p` 预览、`a` 应用、`d` 删除、`P` 新建、`F5/R` 刷新、`j/k`、`Esc` |
| `IgnoreEditor` | `Tab::Ignore` | `Ctrl+s` 保存、`F5` 重载、`Esc` 返回；注明其余键为文本输入 |
| `RepoTree` / `RepoPreview` | `Tab::Repo` 且 `RepoPane::{Tree,Preview}` | 展开/折叠、`t` 日志、`Tab/Shift+Tab` 切预览、`F5/R`、`Esc`；预览焦点另有滚动/横滚 |
| `Popup*`（12 个变体） | 顶层 `Popup` 变体（栈顶优先） | Diff/Blame/FileLog/FileFinder → 查看器键（`/ n N`、`h/l`、`[ ]`、`w`、`f`、`Enter` 等）；Confirm → `y/Y`、`n/N`、滚动、`Esc`；LogSearch/StatusFilter/FileFinder/Switch → 输入/`Enter`/`Esc`（Switch 的输入是直接编辑切换目标，不是过滤分支）；Msg/Output → 滚动/关闭；Help → 滚动/关闭；ChangedPaths → 选择/确认/取消 |

说明：`StatusDiff` / `StatusTree` 的关系已对照 `status.rs::event` 的回落顺序确认。条目表是静态的，绘制时按 `HintState` 的保守谓词过滤不可用项（D4）：状态树仅在选中冲突条目时列 `x`、仅选中已版本化文件时列 `b`、已版本化选中项（文件或目录）才列 `t`、仅有可加/`A` 条目时列 `a`、有可还原目标时列 `r`、暂存集非空时列 `U`、过滤器激活时才列 `Esc`；日志/补丁在空列表（`Log::visible_len`/补丁条目数）时隐藏导航与操作键；`Ctrl+x` 仅在可取消操作运行时出现；提交框仅在已有历史时列 `Tab`。尾部 `Global` 组用紧凑的流式行（`Global 1-5 Switch tab · Ctrl+p Find file · …`，按宽度自动换行）展示，替换原来占 4–5 行的网格。面板页脚只在 `context_supports_help(ctx)` 为真的 9 个上下文（7 个标签页上下文 + Blame/FileLog）显示 `? help`，其余只显示 `Ctrl+h close`。

### 4.3 面板外观（草案）

底部居中（贴在状态栏上方）的浮层，宽度自适应（最宽 96 列或 `area.width - 2`），高度按内容行数决定，最多覆盖状态栏以上的全部区域（`panel_h = min(desired_h, area.height)`），带边框与上下文标题：

```text
┌ Which-key · Status · Files ────────────────────────────────────────────────┐
│ j / k        Move selection     t              File history               │
│ g / G        First / last       /              Filter files               │
│ h / l        Collapse / expand  f              Flat view                  │
│ space        Stage / unstage    c              Commit                    │
│ r            Revert             u              Update                    │
│ Enter / d    Diff / expand      s              Switch branch             │
│ Tab / Shift+Tab  Cycle pane focus                                         │
│ Global  1-5 Switch tab · Ctrl+p Find file · P Save patch · C Clean up     │
│ working copy · i Repository info · F5 / R Refresh · ? Full help          │
│ · q / Ctrl+C Quit                                                         │
│ ? help  ·  Ctrl+h close                                                   │
└────────────────────────────────────────────────────────────────────────────┘
```

说明：上例为选中目录且无冲突/未暂存内容时的实际风格；`Global` 组是紧凑流式行（不再占网格），不可用条目按 `HintState` 隐藏；实际布局随宽度与状态变化。

- 标题：`TITLE.which_key`（"Which-key"） + 当前上下文名；状态栏仍在面板下方可见；
- 列式布局：按显示宽度（`unicode_width`，CJK 占 2 列）计算列宽，列数 = `clamp(inner_width / col_width, 1, 4)`；条目按"列优先"填充（Emacs which-key 风格；行优先实现更简单，二选一）；
- 条目 = 键标签（强调色） + 两个空格 + 简短描述；描述过长按列宽截断补 `…`；
- 放不下的条目在页脚显示 `… more`；页脚按上下文与宽度自适应（优先保留 `Ctrl+h close`，仅在支持 `?` 的上下文显示 `? help`）；完整长描述仍由 `?` 帮助页提供；
- 颜色只用 `Theme` 现有字段（`popup_border` / `title_focused` / `info` / `text` / `dim`），背景用 `Clear` 保证不透底；不新增 palette 语义色；
- 绘制顺序：在状态栏之后、**在弹窗栈之后**（面板在弹窗打开时也能显示），保证覆盖在最上层；面板矩形不覆盖状态栏那一行（面板底边在状态栏上方）；
- 退化终端：`area.width == 0 || area.height == 0` 已有全局守卫；面板自身再检查内区尺寸（如宽 < 30 或高 < 6 时不画），截断/扣减用 `saturating_sub`，配 `draw_with_degenerate_terminal_size_does_not_panic` 同类测试。

### 4.4 与现有提示的关系

- 状态栏 `HINTS` 保留（常驻、精简）；which-key 面板是"当前上下文的速查表"；`?` 仍打开完整帮助页（长描述、分组）；
- 帮助页与 README 增加 `Ctrl+h` 说明；面板 footer 提示 `?` 看完整帮助；
- 未来（可选）让帮助页 / 状态栏 `HINTS` 从同一份 hint 目录派生，消除漂移；首期不强制。

## 5. 架构设计

### 5.1 新模块：`src/components/which_key.rs`

职责：**可见状态 + 上下文渲染**（不拦截按键；按键路由在 `App::handle_input`）。

```rust
pub struct WhichKeyState {
    visible: bool,
}

impl WhichKeyState {
    pub fn new() -> Self;
    pub fn toggle(&mut self);      // Ctrl+h
    pub fn hide(&mut self);        // 任意其他输入到达时
    pub fn is_visible(&self) -> bool;
}
```

- 没有计时器、没有 `Instant`；可用性过滤由 `App::which_key_state()` 提供 `HintState`（见 §5.2），非模态隐藏/放行规则不变；
- 渲染入口（同模块或 `ui`）：

```rust
pub fn draw_which_key(
    f: &mut Frame,
    area: Rect,
    theme: &Theme,
    ctx: HintContext,
    state: &HintState,
);
```

`draw_which_key` 内部调用 `context_hint_groups(ctx)`，按 `state.allows(hint.when)` 过滤，再分别排主上下文（列优先网格）与 `Global` 组（紧凑流式行）。App 传入的是已排除状态栏行的 `main` 区域，在 `draw` 末尾调用，不进入 `Vec<Popup>` 栈（否则会吞键）。列宽按自然描述宽度推导（不人为压窄描述列）；放不下的条目截断并在页脚显示 `… more`。

### 5.2 键位目录：扩展 `src/keys.rs`

核心问题：`all_binding_groups()` 是静态全量帮助表，**描述长、无状态**，不适合直接当面板内容；但也不该再手写一份平行的短描述列表（漂移）。推荐：

- 新增"短描述 + 上下文"的声明表，与现有帮助表**共享键标签与动作语义**：

```rust
pub enum HintContext {
    StatusTree, StatusDiff, StatusCommit, CommitHistory,
    LogList, LogDetail, Patches, IgnoreEditor,
    RepoTree, RepoPreview,
    PopupDiff, PopupBlame, PopupFileLog, PopupFileFinder,
    PopupConfirm, PopupMessage, PopupOutput, PopupSwitch,
    PopupLogSearch, PopupStatusFilter, PopupHelp, PopupChangedPaths,
}

pub struct KeyHint {
    pub keys: &'static str,
    pub short: &'static str,
    pub when: HintWhen,
}
pub struct HintGroup { pub title: &'static str, pub hints: &'static [KeyHint] }
pub struct HintState { /* has_selection / selection_is_file / ... / cancellable_operation / ignore_clean */ }

pub fn context_hint_groups(ctx: HintContext) -> Vec<HintGroup>;
pub fn context_supports_help(ctx: HintContext) -> bool;
pub fn action_label(action: KeyAction) -> &'static str; // 穷尽 match（const fn）
```

`KeyHint` 通过 `const fn when(HintWhen)` 声明可用条件（`Always`/`Selection`/`FileSelected`/`DirSelected`/`ConflictSelected`/`AddableSelected`/`Revertable`/`Stageable`/`Staged`/`FilterActive`/`Items`/`CommitHistory`/`Cancellable`/`DiffContent`/`IgnoreClean`/`VersionedSelection`/`VersionedFile`）；`App::which_key_state()` 从当前标签页与组件只读访问器组装 `HintState`（`StatusTreeComponent::hint_state()`、`CommitComponent::has_history()`、`IgnoreEditor::is_dirty()`、`has_cancellable_operation()` 等）。

- **编译期防遗漏**：给 `KeyAction` 增一个穷尽 `match` 的 `pub fn action_label(action: KeyAction) -> &'static str`（或 `key_label`），新加变体不改就编译失败；`KeyHint` 可由 `(KeyAction, short)` 构造，键标签从 `action_label` 取（多键组合的展示在 label 里统一维护，如 `MoveDown => "j / ↓"`）。这样至少保证"每个动作有键名"，再配现有 `key_match` 单测；
- 新增 `KeyAction::ToggleWhichKey`，`key_match` 匹配 `ev.code == KeyCode::Char('h') && ev.modifiers.contains(KeyModifiers::CONTROL)`（与 `CancelOperation`/`IgnoreSave` 等 Ctrl 组合的写法一致）；
- `all_binding_groups()`（帮助页）与 `context_hints()`（面板）**首期可共存**：帮助继续用原长描述，面板用短描述；但两者都引用同一份 `action_label` 键名。后续可把帮助分组从上下文表派生，并把状态栏 `HINTS` 也派生，彻底单源（可选，不在本期必须）；
- 测试：每个 `HintContext` 至少有一条；每条 `short`/`keys` 非空；`action_label` 覆盖全部 `KeyAction`（穷尽 match 天然保证）；帮助页测试补充 `Ctrl+h`。

### 5.3 App 集成（`src/app.rs`）

1. **状态字段**：`which_key: WhichKeyState`（在 `App::new` 初始化）；`which_key_state()` / `has_cancellable_operation()` / `is_cancellable_label()` 组装动态过滤快照。
2. **`handle_input` 顶部**（在弹窗分发与 `fatal_error` 检查之前）：
   ```rust
   self.which_key.hide();                    // 任何输入先隐藏面板（事件不消费，继续原路径）
   if let Event::Key(k) = ev
       && key_match(k, KeyAction::ToggleWhichKey)
   {
       self.which_key.toggle();              // Ctrl+h 全局拦截：弹窗/编辑器里也生效
       return Ok(());
   }
   ```
   之后按原顺序：弹窗 → `fatal_error` → 标签页 → App 级快捷键。由于 `hide()` 只隐藏面板、不消费事件，下一次按键照常执行（满足 G3）。
   - `Event::Paste` / `Event::Resize` 也会走顶部 `hide()`（只隐藏，不拦截）；
   - 注意 `?` 在提交框/`.svnignore` 中是文本字符，不能被全局拦截；`Ctrl+h` 用 `KeyCode::Char('h') + CONTROL` 匹配，在 `commit.rs` / `ignore_editor.rs` 之前就被拦截；
   - `fatal_error` 且无弹窗时的退出行为：`Ctrl+h` 会在 fatal 检查之前被消费一次，下一次任意按键仍按原逻辑退出（可接受；实现时也可把 fatal 检查放在拦截前，由实现定）。
3. **上下文解析**：`fn which_key_context(&self) -> HintContext`（`&self`，仅读状态）：
   ```text
   popups.last() → 映射到 Popup* 上下文
   active_tab:
     Status  → match status.focus { Tree => StatusTree, Diff => StatusDiff, Commit => StatusCommit }
     Log     → match log.focus { List => LogList, Detail => LogDetail }
     Patches → Patches
     Ignore  → IgnoreEditor
     Repo    → RepoTab（或按 repo.focus 细分）
   ```
   面板每次绘制时实时解析（面板显示期间若异步弹窗打开/上下文变化，内容随之变化；不需要额外事件）。
4. **`draw`**：在弹窗绘制之后：
   ```rust
   if self.which_key.is_visible() {
       let ctx = self.which_key_context();
       let state = self.which_key_state();
       which_key::draw_which_key(f, main, &self.ctx.theme, ctx, &state);
   }
   ```
   终端过小时由绘制函数内部跳过；`which_key_state()` 仅填充当前标签页对应的字段（Log 用可见行数、Patches 用补丁条目、Status 用状态树 + 当前 diff 的 `has_content()`），避免跨上下文泄漏谓词状态。
5. **不修改** `main.rs` / `queue.rs` / `svn/`；无新通知类型。

### 5.4 数据流

```text
用户按 Ctrl+h ─> select_event ─> App::handle_input
                                   ├─ ToggleWhichKey? → toggle()，return（仅此键不 hide）
                                   └─ which_key.hide() → 原分发路径（弹窗/标签页/App 键）
其他输入 ───────> App::handle_input 顶部 hide() → 原逻辑照常执行
每轮循环末尾 App::draw：标签页 → 状态栏 → 弹窗 → (visible) which-key 覆盖层
```

## 6. 关键细节与取舍

### 6.1 触发键位：为什么 Ctrl+h 可行 / 有什么注意点

| 候选 | 结论 | 说明 |
| --- | --- | --- |
| **`Ctrl+h`**（已确认 D1） | 采用 | crossterm 把 `0x08` 解析为 `Char('h')+CONTROL`；现有 `keys.rs` 无 `Ctrl+h` 绑定；`?` 保留帮助页不冲突；不需要改事件循环 |
| `F1` | 用户否决 | Mac 需 Fn+F1；部分终端截获 F1；且用户偏好 Ctrl+h |
| `?` | 不采用 | 提交框与 `.svnignore` 中输入 `?` 是文本；会改变现有全量帮助行为；帮助长描述不适合做面板短内容 |
| `Ctrl+k`/`Ctrl+g` | 备选 | `tui-textarea` 绑定 `Ctrl+k`（删到行尾）、`Ctrl+h` 已绑定但会被顶部拦截；若 Ctrl+h 在目标终端有冲突可一行切换 |
| `Space` leader | 不采用 | `space` 目前是暂存/标记键，冲突严重；需要重做按键体系，不在范围 |

需要知晓的副作用与风险（均不影响可行性）：

1. **终端配置差异**：若某个终端的 Backspace 配置为发送 `0x08`（"Delete sends Control-H"），则按 Backspace 会被 crossterm 解析成 `Ctrl+h` 并打开面板。svnui 此前没有 Ctrl+h 绑定，所以这是新增的终端配置敏感点；现代终端默认 Backspace = `0x7F`、Ctrl+h = `0x08`，正常可用。若遇到问题，改 `key_match` 一个分支即可换键。
2. **`.svnignore` 编辑器失去 Ctrl+h 退格**：`tui-textarea` 默认把 `Ctrl+h` 当 `delete_char`；由于全局拦截在最顶部，`.svnignore` 编辑器里 `Ctrl+h` 改为打开面板（普通 Backspace 仍可删除；提交框原本就忽略 Control 字符，行为不变）。
3. **弹窗内触发**：`Ctrl+h` 拦截在弹窗分发前，因此 confirm/搜索/文件查找等弹窗里按 `Ctrl+h` 会显示该弹窗的上下文，之后按键仍交还弹窗处理（满足 G3）。

### 6.2 性能

| 场景 | 开销 |
| --- | --- |
| 面板隐藏 | 无任何额外唤醒/计时器；输入事件仅一次 `hide()`（bool 写）；绘制无变化 |
| 面板可见 | 生成少量行（O(条目数)，约 10–30 条）；每次绘制有少量小分配（分组 Vec + 单元格 String），可忽略；覆盖层绘制一次 |
| 内存 | `WhichKeyState` 一个 bool；提示表为 `&'static` 常量 |

### 6.3 与写操作/退出/弹窗的交互

- 有写操作进行中（`pending_mutations > 0`）不影响手动面板展示；`q` 在写操作期间仍按原逻辑提示等待；
- `Ctrl+h` 在 confirm 弹窗打开时显示 Confirm 上下文（`y / n / Esc`），再按 `y` 会先隐藏面板并把 `y` 交给弹窗（不吞键）——顺序由 `handle_input` 顶部逻辑保证；
- `?` 在面板可见时：顶部 `hide()` 先隐藏面板，再把 `?` 交给正常流程打开 Help（符合"任意键放行"）；
- 面板显示期间后台异步通知改变了上下文（如自动弹出错误消息弹窗）：下一次重绘改用新的 `which_key_context()` 内容；不会吞掉弹窗自己的按键。

## 7. 测试策略

| 层次 | 覆盖点 |
| --- | --- |
| `components::which_key` | `toggle`/`hide`/`is_visible` 状态转换；每个 `HintContext` 有内容；TestBackend 下检查标题/键/描述可见；动态过滤：空树/修改文件/冲突/未版本化、DiffContent/DirSelected、Log/Patches 空列表、提交历史、IgnoreClean、Global Cancellable；Global 流式行在 26–94 列下不溢出；窄终端列数退化；超长描述截断不越界；CJK 宽度对齐；0 尺寸/极小尺寸不 panic；颜色取自 `Theme`（取样断言可选） |
| `keys` | `action_label` 穷尽 match（编译期）；每个上下文非空；键/短描述非空；`HintState::allows` 覆盖全部 `HintWhen`；`Ctrl+h` 匹配 `ToggleWhichKey` 且不被其他动作匹配；现有 `help_lists_current_features` 保持通过并补 `Ctrl+h` 断言 |
| `app` | `handle_input` 顶部：面板可见时按业务键→面板隐藏且动作仍执行；`Ctrl+h` toggle 在普通标签页、提交框聚焦、`.svnignore` 编辑器、弹窗内均生效且被消费；`?` 先隐藏再开帮助；`which_key_context` 各 tab/focus/popup 映射；`which_key_state` 对选区/日志/补丁/提交历史/ignore 脏态/可取消操作/diff 加载态的组装；`draw` 在弹窗上层绘制（取样缓冲）；退化终端不 panic |
| 既有门禁 | `cargo fmt --all --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test --all-targets`、`cargo llvm-cov --fail-under-lines 80` |

注：无计时器相关测试（不需要 sleep / mock 时钟）；`App` 集成测试直接调用 `handle_input`/`draw`。

## 8. 实施范围

1. `keys.rs`：新增 `HintContext`、`KeyHint`、`context_hints()`、`action_label()`（穷尽 match），以及 `KeyAction::ToggleWhichKey`（`Ctrl+h`）；`all_binding_groups()` 补 `Ctrl+h` 帮助条目（长描述）。
2. 新增 `components/which_key.rs`：`WhichKeyState` + `draw_which_key`（列式布局、截断、边框、上下文标题）；`components/mod.rs` 声明模块；`strings.rs` 加标题/文案常量。
3. `app.rs`：字段与初始化、`handle_input` 顶部 `hide()` + `Ctrl+h` 拦截、`which_key_context()`、`draw` 末尾绘制；弹窗上下文映射。
4. 文档：README/README_EN 与帮助页补 `Ctrl+h` 说明；`docs/demos` 若涉及快捷键录制需同步（可选加演示脚本）。
5. 测试与门禁全绿；覆盖率达标。
6. **不改** `main.rs`、`queue.rs`、`svn/`、`ui/style.rs`（除非需要新增 Theme 字段，按约定需同步语义测试）。

后续可选（非本期）：帮助页与状态栏 `HINTS` 从同一 hint 目录派生；弹窗上下文细化；leader key 体验。

## 9. 备选方案与取舍

| 方案 | 结论 | 原因 |
| --- | --- | --- |
| 把 which-key 面板放进 `Vec<Popup>` 栈 | 不采用 | 弹窗是模态的，会吞掉下一次按键；用户需要按两次才能执行操作；居中比例矩形不适合底部提示条 |
| 空闲计时/自动弹出（`select!` 超时、ticker） | 不采用（D2） | 本项目大部分是单键操作，无需 prefix/idle 体验；避免额外唤醒与状态复杂度 |
| 定时自动隐藏 | 不采用（D2/D4 简化） | 手动触发由用户控制，下一次输入自然关闭；减少计时状态 |
| 动态可用性过滤（按选区隐藏/置灰） | 采用轻量版（D4） | 每条提示只加保守条件（`HintWhen`），不重写分发；高可用且不牺牲静态表可维护性 |
| 直接复用 `all_binding_groups()` 静态内容 | 不采用为最终方案 | 内容不随标签页/焦点/弹窗变化、描述过长；仅可作为文案来源参考 |
| 新建一份面板文案，不管帮助页 | 部分接受 | 用 `KeyAction` 穷尽 label + 上下文表缓解漂移；后续可合并单源 |
| `F1` 触发 | 不采用（D1） | 用户明确要求 Ctrl+h |
| 环境变量/CLI/配置延迟 | 不采用（D5） | 功能完全由快捷键触发，无需配置 |
| 面板底部覆盖 vs 顶部覆盖 | 底部（D6） | 与 which-key echo area 习惯一致，状态栏仍可见；会临时盖住状态页底部提交框，但用户主动按 Ctrl+h 可接受 |
| 列优先 vs 行优先填充 | 列优先（接近 which-key），或首期行优先 | 列优先阅读顺序与 Emacs 一致；行优先实现更简单、在列数变化时序号更直观；渲染成本相同，建议列优先并在窄屏退化为单列 |

## 10. 已决定事项（原开放问题，实现已落地）

1. **填充顺序**：列优先（Emacs which-key 风格），窄屏退化为单列；`Global` 组压缩为紧凑流式行（不再单独占网格）。
2. **`.svnignore` 编辑器里 `Ctrl+h`**：全局拦截优先，打开面板；编辑器退格使用 Backspace。终端需要 Backspace 发送 `0x7F`（Ctrl+h 发送 `0x08`），README 中已说明；不接受该取舍时可改 `key_match` 一行换键。
3. **弹窗上下文覆盖范围**：覆盖全部 12 个 `Popup` 变体，并额外处理提交框的最近消息选择器（`CommitHistory` 模态子状态）；页脚 `? help` 只在实际支持 `?` 的上下文显示。
4. **动态可用性过滤**：采用保守谓词隐藏明确不可用的项（见 §4.2）；提交框补列 `Shift+Tab`、`F5`、`Ctrl+p`、`Ctrl+x`（仅可取消操作运行时）与 `Ctrl+C`；`.svnignore` 编辑器仅在无未保存修改时列 `Ctrl+C`。

已知限制：终端/系统若把 Backspace 配置为发送 `0x08`，会在文本输入中显示面板；Windows 下 `Ctrl+h` 的终端事件解析未在真实终端手工冒烟（实现依赖 crossterm 事件模型）。

## 11. 参考

- Emacs which-key 行为与默认参数：`which-key-idle-delay`、`which-key-show-early-on-C-h`、`which-key-popup-type`、`which-key-max-description-width`（仅作对照；本设计不复刻 prefix/idle）
- 项目内相关位置：
  - 按键定义与帮助表：`src/keys.rs`（`KeyAction`、`key_match`、`all_binding_groups`）
  - 输入分发：`src/app.rs::handle_input`、`App::draw`
  - 焦点状态：`src/status.rs::PaneFocus`、`src/components/log.rs::LogPane`、`src/components/repo.rs::RepoPane`
  - 弹窗枚举与布局：`src/popups/mod.rs`
  - 绘制辅助：`src/ui/mod.rs`（`popup_area`、`render_lines`、`truncate`）
  - 主题与配色约定：`src/ui/style.rs`；文案规范：`src/strings.rs`、`agent.md`
  - 已有帮助弹窗：`src/components/help.rs`
  - 状态栏提示：`src/status.rs::HINTS`、`src/components/{log,patches,ignore_editor,repo}.rs::HINTS`
  - 键盘解析：crossterm 0.29 `src/event/sys/unix/parse.rs`（`0x01..=0x1A` → Ctrl+字母；`0x7F` → Backspace）；`tui-textarea-2/src/textarea.rs`（`Ctrl+h` → `delete_char`）
