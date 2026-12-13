# 提交历史选择器（Tab picker）设计

> 状态：已实现（v0.4.58）
>
> 涉及模块：`src/components/commit.rs`、`src/identity.rs`、`src/svn/{mod,parser,models}.rs`、`src/app.rs`、`src/ui/style.rs`
>
> 面向读者：维护者、后续要改选择器/作者识别的贡献者

---

## 1. 背景

提交信息栏支持按 `Tab` 从最近的提交历史里回填消息（避免重复手敲）。原来的实现有一处明显的体验缺口：

- 候选集只取**最新若干条**（按日志加载顺序），在多人活跃的仓库里，列表里大半是别人的提交；
- 没有作者概念，也就无法把"我自己最近用过的措辞"优先摆到最前面；
- 看不出某条消息是谁写的。

目标：让 `Tab` 打开时，**优先列出我自己最近的 10 条提交信息**，不足 10 条时再用最新消息补满；并用颜色区分"自己 / 他人"，同时显示作者名。

## 2. 目标与非目标

### 2.1 目标（验收口径）

| # | 行为 |
| --- | --- |
| G1 | 候选窗口为**最近 100 条**修订（与日志页首屏同源），按"最新在前"排列 |
| G2 | 窗口内**自己的提交**排在最前；最多列 10 条 |
| G3 | 自己的不足 10 条时，用窗口内**其余提交**按"最新在前"补满 10 条 |
| G4 | 自己的提交与其余提交用颜色区分；作者名显示在**行首固定 10 列**，消息对齐 |
| G5 | 选中回填**只插入消息正文**，绝不插入作者名 |
| G6 | 无法判断"自己是谁"时，退化为"最新 10 条消息"的旧行为，不报错、不误标 |
| G7 | 新增流程不阻塞 UI：`svn auth`、`svn log` 均走后台线程 + 通知 |

### 2.2 非目标

- 不做"按作者过滤日志页"或"日志页高亮自己的提交"；
- 不做消息去重（历史行为保持不变，重复消息仍可能出现多条）；
- 不引入配置文件；不做手动指定账号（见 §13 备选方案）；
- 不改变提交流程本身（权限、暂存集合、提交范围）。

## 3. 用户可见行为

### 3.1 交互

| 键 | 行为 |
| --- | --- |
| `Tab`（提交框聚焦，选择器关闭） | 打开选择器（历史为空时静默吞掉按键，焦点不跳走） |
| `Tab` / `↓`（选择器打开） | 选中项下移 |
| `↑` | 选中项上移 |
| `Enter` | 回填选中行**消息正文**并关闭 |
| `Esc` | 关闭，不回填 |

选择器是**模态**的：打开期间其他按键一律吞掉（不会插入字符、不会触发 `Ctrl+s` 提交）。`Shift+Tab`（含 `BackTab` 编码）不移动选中项，关闭选择器后仍按原语义切换焦点。

### 3.2 行格式

```text
┌Recent commit messages (yours first)──────────────────────────┐
│alice       修复登录态丢失的问题                              │
│alice       refactor: 抽公共分页 helper                       │
│bob         feat: 支持只读浏览                                │
│kenshin     调整默认窗口尺寸                                  │
└──────────────────────────────────────────────────────────────┘
```

示例中前两行是自己、后两行是他人；作者列按**显示宽度**对齐（CJK 字符占两列）。

- 行首作者列固定 `AUTHOR_COL = 10` 个**显示列**：不足补空格，超出截断为 `a-very-lo…`；
  宽字符（CJK）按 2 列计算。作者列之后固定两个空格，再是消息正文。
- 自己：`Theme::history_own`（正文色 + 粗体）；他人：`Theme::history_other`（灰色）。
  选中行额外叠加 `selection_bg` 背景（前景色与背景色互不覆盖，见 §9）。
- 消息过长由终端/缓冲区裁剪，**不会换行**到提交栏；作者名因为在前缀，永远不会被消息挤出屏幕。
- 作者名为空（异常仓库）时该列只留空格，不影响消息。

### 3.3 排序与填充示例

窗口（最新在前）：`r9 自己`、`r8 bob`、`r7 自己`、`r6 bob`、`r5 自己`、`r4 kenshin`。

结果：`r9 自己` → `r7 自己` → `r5 自己` → `r8 bob` → `r6 bob` → `r4 kenshin`（共 6 条，不足 10 就只列 6 条）。

也就是两个块：**自己的块（新→旧）** + **补满块（其余，新→旧）**；自己的已有 10 条时不再出现补满块。

## 4. 总体架构

```text
App::start ──> svn info ──> Info(Ok)
                ├─> svn status
                ├─> svn log -l 100 ──> Log(Ok) ──> CommitComponent::set_history
                └─> svn auth ──> Auth(Ok/Err) ──> App::resolve_me
                                                  └─> identity::resolve_author ──> set_me

F5 / 操作后刷新 / svn switch / 提交成功 ──> svn log -l 100 ──> Log(Ok)（同上）

svn commit ──> Commit(Ok) ──> committed_revision("Committed revision N.")
                             └─> learn_author_from = Some(N)

Log(Ok) 含 rN ──> App::learn_author ──> me = author(rN) ──> set_me
```

- **数据只从普通 `svn log` 通知进入选择器**。全历史搜索结果（`LogSearch`）、翻页追加（`LogAppend`）、文件历史（`FileLog*`）都不会改写候选窗口——否则"最近 100 条"会被搜索结果的稀疏集合污染。
- 作者解析与日志加载**互不依赖**：两个通知谁先到都能得到最终一致的列表（`set_history` 与 `set_me` 各自触发重算）。
- 提交成功后的日志刷新既给日志页更新，也让选择器包含刚提交的那条，并借机校正"我是谁"（§6.4）。
- 选择器本身不关心"是谁提交的"以外的任何仓库状态：它只持有候选窗口、`me` 与选中下标，渲染时按 `own` 选颜色。

## 5. 数据模型

`src/components/commit.rs`：

| 类型/字段 | 含义 |
| --- | --- |
| `HistoryEntry { message, author }` | 候选：提交信息首行 + `svn:author` |
| `HistoryRow { message, author, own }` | 展示行：`own` 决定配色 |
| `history_raw: Vec<HistoryEntry>` | 扫描窗口，最多 `HISTORY_SCAN_LEN = 100` 条 |
| `me: Option<String>` | 当前客户端账号；`None` = 无法判定 |
| `history: Vec<HistoryRow>` | 由 `history_raw` + `me` 推导出的展示列表，最多 `HISTORY_PICKER_LEN = 10` |
| `history_open / history_sel` | 选择器开关与选中下标（下标始终针对 `history`） |

`src/svn/models.rs::Credential { realm, username }`：`svn auth` 输出的一条缓存凭据。只保留发现账号所需的最小信息，**不读取、不保存密码**。

## 6. 作者识别（核心难点）

### 6.1 为什么不能直接用现成字段

SVN 没有"当前用户"查询（没有 `svn whoami`）：

- `svn info` 的 `Last Changed Author` 是"最后一次改动者"，刚 checkout 时甚至为空，**不代表本客户端账号**；
- `svn info --show-item` 没有可用的用户项；
- `svn log` 只回显已经写入的 `svn:author`，无法回答"我将以谁的身份提交"。

SVN 层面唯一可用的本地信号是客户端凭据缓存：`svn auth`（svn ≥ 1.9）。

### 6.2 解析链

`src/identity.rs::resolve_author(creds, repo_root, os_user)`（纯函数，无 IO）：

1. **同主机凭据**：`realm` 形如 `<scheme://host:port> realm-name`；取其中 host 与 `repo_root` 的 host 相同（比较时忽略大小写与端口）的凭据。若这些凭据的 username 全部一致，则采用。
2. **无 URL 的 realm**：`file://` 仓库的 realm 是裸 UUID（没有 URL），此时取这类凭据中**全体一致**的 username。
3. **OS 账号**：`%USERNAME%`（Windows 优先）/ `$USER`（其他平台）；`file://` 仓库的提交作者就是 OS 账号。
4. 都没有 → `None`。

设计取舍：

- **绝不用别的服务器的凭据**。同名账号在多台服务器上很常见（公司账号常被复用），拿它来标记可能把同事的提交标成"自己"。宁可判不出（退化为旧行为）。
- 用户名比较先 `trim()` 再精确匹配：`svn:author` 与缓存 username 都由同一服务端生成，大小写/字形一致；忽略大小写反而可能把不同账号合并。
- 判错的兜底是安全的：如果解析出的名字在候选窗口里没有提交，`own` 集合为空 → 列表自动退化为"最新 10 条"，与改造前完全一致。

`svn auth` 的输出形如：

```text
Credential kind: svn.simple
Authentication realm: <svn://127.0.0.1:3690> myrealm
Password cache: keychain
Username: alice
```

`src/svn/parser.rs::parse_auth` 只依赖标签行：读到 `Username:` 即结束当前凭据；SSL 证书块（无 username）与"缓存为空"的提示行自然被忽略。标签是英文，因为 svn 层统一固定 `LC_MESSAGES=C`；**不使用** `--show-passwords`，因此 macOS keychain 不会被解锁。

### 6.3 何时触发解析

| 触发点 | 说明 |
| --- | --- |
| `Info(Ok)` | 启动拿到工作副本信息后，同时发起 `svn auth`（realm→host 匹配需要 `repo_root`） |
| `Auth(Ok/Err)` | 缓存凭据到达；`Err`（svn 1.8 无子命令、缓存不可读）当作"没有凭据"，静默降级 |
| `Log(Ok)` | 日志到达后再给一次机会（凭据可能先到） |
| `RefreshInfo(Ok)` | `svn switch` 等操作刷新仓库信息后重试 |

`App::resolve_me` 在 `me` 已确定后直接返回（一次成功即可）；未确定时每次通知都廉价重试。解析结果通过 `CommitComponent::set_me` 下发，组件立即重算展示列表。

### 6.4 用"自己的提交"反过来学习作者

`svn auth` 覆盖不到所有环境：svn < 1.9、Windows SSPI、Linux GSSAPI、外部凭据管理器（1Password 等）都可能让缓存里没有账号；此时 OS 账号兜底也可能对不上（如 Kerberos principal 形如 `user@REALM`）。

因此引入**最权威的信号：自己刚提交的那个修订**。

```text
Commit(Ok(out)) ──→ committed_revision(out) = Some(N)
                    learn_author_from = Some(N)
刷新日志 ──→ Log(Ok(entries))
             ├─ 含有 rN 且 author 非空 → me = author(rN)（覆盖之前的猜测）
             └─ 不含 rN（例如日志是提交前的旧请求）→ 保留标记，等下一页
```

实现要点（`src/app.rs`）：

- `committed_revision` 解析 `svn commit` 成功输出里的 `Committed revision N.`（英文受 `LC_MESSAGES=C` 保证）。
- `learn_author(entries)` 只接受**恰好含有该修订**的日志页；作者为空则视为无效，不消费标记。
- 学习会**覆盖**已有的猜测值：提交成功时的作者就是本客户端账号，比缓存推断更可信，也能纠正猜错的情况。
- `Commit(Err)` 不设置标记；日志失败时标记保留，下一次成功日志（F5/刷新）仍可完成学习。
- 与乱序保护配合：`Log` 通知先按请求序号丢弃过期结果（`last_log_id`），再进入学习逻辑，避免用旧页误导。

### 6.5 失败模式与降级矩阵

| 场景 | 解析结果 | 选择器表现 |
| --- | --- | --- |
| 网络仓库，缓存有本 host 凭据 | username | 正常区分 |
| `file://` 仓库，缓存里只有一个账号 | username | 正常区分 |
| svn 1.8（无 `svn auth`） | OS 账号或 `None` | 名字对得上就区分，否则退化为最新 10 条 |
| SSPI/GSSAPI/外部凭据管理器 | OS 账号或 `None` | 同上；**首次提交后**通过 §6.4 校正 |
| 缓存含多个不同账号（同 host 或跨 host） | 可能 `None` | 退化为最新 10 条（不会误标） |
| 判出的名字在窗口内无提交 | username | 退化为最新 10 条（不会误标） |
| 提交成功但日志刷新失败 | 保持旧值，标记保留 | 下次日志成功时补学 |

## 7. 候选窗口与取数

### 7.1 窗口大小

`HISTORY_SCAN_LEN = 100` 同时是**初始日志页的条数**：应用里所有"加载普通日志"的位置都传这个常量（启动、F5/操作后刷新、搜索退回普通列表、提交后刷新、`svn switch` 后重载）。窗口的口径与日志页完全一致：以当前工作副本路径为范围、跟随 copy history 的 `svn log`，**不是**全仓库最新的 100 条。这样定义的好处：

- 选择器与日志页**永远看到同一批修订**，不会出现"日志里有、回填里没有"的割裂；
- 只有一个常量需要维护，避免两处分别写死 50/100 而漂移。

代价是首屏 `svn log -v` 比原来多 50 条（含变更路径）。这是可接受的：日志请求本来就在后台线程执行，首屏多几十条消息/路径对本地或局域网仓库影响很小；如果真的对超大仓库敏感，可以改成独立的、不带 `-v` 的 `svn log -l 100` 请求（§13）。

### 7.2 刷新时机

| 触发 | 是否更新选择器 |
| --- | --- |
| 启动时 `Info` 到达后 | ✅ 首次加载 |
| 手动刷新 / 操作后刷新（`NeedsUpdate::LOG`） | ✅ |
| 提交成功 | ✅（并且触发 §6.4 学习） |
| `svn switch` 成功 | ✅（分支历史整体变化） |
| 全历史搜索 / 翻页 / 文件历史 | ❌（不污染"最近 100 条"窗口） |
| 日志加载失败 | ❌（保留上一次的候选，不清空） |

## 8. 选择算法

`src/components/commit.rs::pick_history(raw, me, cap)`：

```text
own_rows = raw 中 author == me 的前 cap 条（raw 已按新→旧）
fill     = 按 raw 顺序追加非 own 条目，直到总数为 cap
返回 own_rows + fill
```

- 复杂度 O(100)、分配 O(10)，每次 `set_history`/`set_me` 重算一次，开销可忽略。
- `me = None` 或窗口内无匹配：`own_rows` 为空，结果就是 `raw` 的前 10 条——即改造前的行为。
- 保留重复消息：同一条消息被自己/他人多次使用会出现多行，这是历史行为，不在本次范围内改变。
- 选中下标在重算后会被限制到新列表范围内（`rebuild_history`），避免数据变化后越界。

## 9. 渲染

`CommitComponent::draw_history_picker` 在选择器打开且列表非空时，会先 `Clear` 一块区域，再在提交栏上方绘制浮层：

1. 高度 = `行数 + 2`（边框），但不超过提交栏上方可用空间（`area.y`）；空间不足 3 行直接不画。
2. 标题 `Recent commit messages (yours first)`。
3. 选中项保持在可见窗口内（`offset` 计算），滚动时列表跟手。
4. 每行两个 span：`author_prefix(author, 10)` + 消息正文；颜色按 `own` 取 `history_own` / `history_other`。
5. 选中行用 `render_lines` 的 highlight 叠加 `selection_bg`。

`render_lines` 的实现顺序是"先给整行设置背景样式，再写入行内 span 样式"；ratatui 的样式合并只覆盖非空字段，因此**背景高亮与前景色/粗体可以共存**。宽字符由 `unicode-width` 计算列宽（截断时用 `…`，不会切出半个字符）。

## 10. 状态与生命周期

```text
history_raw(≤100) ──set_history──> rebuild_history ──> history(≤10) ──> draw
me ────────────────set_me────────> rebuild_history ──> history_sel 夹紧

Tab    ──> history_open = true（列表非空时），history_sel = 0
Enter  ──> textarea 整体替换为 row.message，history_open = false
Esc / unfocus ──> history_open = false
```

- `set_history` 只替换扫描窗口并重算；`set_me` 只改身份并重算；两者顺序无关。
- 选择器打开时若列表被刷新（例如后台日志重算），选中下标会被夹紧，避免指向不存在的行。
- 回填会整体替换输入框内容（不是追加），并把光标放到末尾；这是改造前既有语义。

## 11. 线程、通知与一致性

- 新增 `AsyncSvnNotification::Auth(Result<Vec<Credential>, String>)`；`Info(Ok)` 同时发起 `status`、`log`、`auth` 三个后台请求，`pending += 3`，每个通知在 `handle_async` 统一 `pending -= 1`。
- `svn auth` 只读本地缓存（`Svn::run_in` 固定 `LC_MESSAGES=C`、`--non-interactive`），失败不弹错误、不置 `fatal_error`。
- `Log` 通知沿用既有请求序号机制：旧结果在进入选择器/学习逻辑之前就被丢弃，因此乱序完成不会回退列表。
- `Auth` 与 `Log` 没有依赖顺序：先到的一方只完成自己那半，另一方到达后 `resolve_me`/`set_history` 再补齐。

## 12. 兼容性、安全与性能

### 12.1 兼容性

| 维度 | 处理 |
| --- | --- |
| svn 版本 | 最低支持仍是 1.8；`svn auth` 自 1.9 起可用，1.8 上静默降级（可用 §6.4 学习） |
| 仓库类型 | `http(s)`/`svn://`/`svn+ssh` 按 realm 的 host 匹配；`file://` 走"无 URL realm → OS 账号" |
| 平台 | Windows 取 `%USERNAME%`（避免 MSYS 的 `$USER` 干扰），其他平台取 `$USER` |
| 作者名 | CJK 名按 2 列计算；超过 10 列截断（如 6 个汉字只显示前 4 个 + `…`） |
| 终端 | 颜色复用既有语义色板，不新增颜色；16 色终端下"亮 + 粗 / 灰"通常仍可区分，作者名本身也是文本信号 |

### 12.2 安全与隐私

- 不传 `--show-passwords`：`svn auth` 不会读取（也不会解锁）keychain 中的密码，只使用用户名与 realm。
- 凭据只在本进程内用于比较作者名，不落盘、不显示、不传输。
- 不访问网络：`svn auth` 是纯本地子命令。

### 12.3 性能

| 项 | 量级 |
| --- | --- |
| 候选窗口 | 100 条（内存：消息首行 + 作者名） |
| 每次重算 | O(100) 扫描 + 最多 10 次克隆 |
| 渲染 | 仅可见行（虚拟化由 `render_lines` 保证） |
| 首屏日志 | 相对改造前 50 → 100 条，`-v` 变更路径随之增加；仍为后台请求 |
| 持久化 | 无：候选窗口与 `me` 都只在内存中，重启后由启动时的日志/凭据重新建立 |

## 13. 备选方案与取舍

| 方案 | 结论 | 原因 |
| --- | --- | --- |
| 环境变量（如 `SVNUI_AUTHOR`）手动指定账号 | 未采用 | 产品决策：只做自动检测；§6.4 已覆盖检测不到的主要场景。保留为将来可加的逃生口 |
| 按最长作者名动态对齐 | 未采用 | 一个人的长账号名会挤压整列/消息；固定 10 列更稳定，超长截断 |
| 作者名放行尾 | 未采用 | 消息一长作者就被裁掉；放行首还能顺带保证作者可见 |
| 单独的 `svn log -l 100` 只给选择器 | 未采用 | 需要新通知类型 + 多处触发；若想降低开销而用 `-q`，消息正文也没了，不可行；把首屏扩到 100 更简单且与日志页同源 |
| 纯时间倒序、只高亮自己的 | 未采用 | 不满足"优先列出自己的" |
| 消息去重 | 未采用 | 改变既有语义；历史里重复消息很常见，去重规则（保留哪条、作者取谁）需要额外的产品决策 |
| 日志页也高亮自己的提交 | 未采用 | 本次只聚焦提交回填；日志页配色另有语义（路径动作） |

## 14. 已知限制与后续可能

1. **凭据推断只做一次**：`me` 一旦被解析出来，`resolve_me` 不再重算（提交后的学习除外）。因此切换到另一台服务器的仓库（`svn switch` 跨仓库）后，`me` 可能仍是旧值；首次提交会通过 §6.4 纠正。若需要更严格，可在 `RefreshInfo` 检测到 `repo_root` 变化时清空 `me` 重新解析。
2. **同 host 多账号**不会弹选择，直接退化为 OS 账号/`None`；如果后续想要"手动指定账号"，可加一个设置项或环境变量。
3. **CJK 账号名**超过 10 列会被截断为约 4 个汉字 + `…`；常见账号名较短，暂不处理。
4. **消息超长**时正文被终端裁剪（作者不受影响）；若需要"正文截断 + 保留完整作者"，需在绘制时按 `area.width` 做宽度感知截断。
5. **学习只发生在提交之后**：如果用户从不提交、且凭据不可读，选择器会一直是"最新 10 条"。

## 15. 测试策略

| 层次 | 覆盖点 |
| --- | --- |
| `components::commit` | 排序/补满/0 条 own/`me=None`/100 窗口截断/重复消息、选中回填只写消息、作者列对齐与截断、窄终端裁剪、选中行不越界 |
| `identity` | 同 host 匹配（忽略大小写与端口）、异 host 凭据被忽略、`file://` 无 URL realm、多账号歧义、OS 账号兜底、空 username、URL 解析形状（`svn+ssh`、IPv6、`file://`） |
| `svn/parser` | `svn auth` 多块解析（含 keychain 行）、SSL 证书块忽略、空缓存提示、空输出 |
| `app` | `Auth`/`Log` 到达顺序两种都正确排序；提交成功学习并纠正错误猜测；日志页不含新修订时不误学；空作者不消费标记；提交失败不学习；`Info` 触发三个请求；真实双作者仓库端到端（真实 `svn log` + 选择器顺序） |
| 渲染 | 自己/他人前景色取样、选中行背景与前景共存、作者列位置 |
| CI | `fmt`、`clippy -D warnings`、三平台测试、覆盖率 ≥ 80%、stress harness |

本地验证：

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo llvm-cov --fail-under-lines 80   # CI 门禁；干净克隆下才有稳定读数
```

## 16. 参考

- 选择器组件：`src/components/commit.rs`（`HISTORY_PICKER_LEN`、`HISTORY_SCAN_LEN`、`AUTHOR_COL`、`pick_history`、`draw_history_picker`）
- 作者解析：`src/identity.rs`（`resolve_author`、`os_user`、`url_host`、`realm_host`）
- 凭据解析：`src/svn/parser.rs::parse_auth`；模型：`src/svn/models.rs::Credential`
- 异步入口：`src/svn/mod.rs::Svn::auth`、`AsyncSvnNotification::Auth`
- 装配：`src/app.rs`（`resolve_me`、`learn_author`、`committed_revision`、`Info`/`Auth`/`Log`/`Commit`/`RefreshInfo`/`Switch` 分支）
- 配色：`src/ui/style.rs`（`history_own`、`history_other`）
- 用户文档：`README.md`、`README_EN.md` 的"暂存/提交"与快捷键表
