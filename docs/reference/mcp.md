# MCP 工具与错误处理

[配置客户端](../guide/zh/clients.md)后，先查看当前连接的 `tools/list`。工具会随授权变化。遇到结果不明的写入，重新观察再决定下一步。

## 工具范围

- `phone-readonly` 提供该身份名下副屏的界面树、条件等待、截图和 `phone://status`。`phone-act` 提供副屏管理、点击、滑动、按键、输入、启动应用、滚动阅读、批量操作和接手恢复。手机最多同时运行三个副屏，同名副屏也按证书身份区分。
- 每个远程身份都需手机签发证书。远程客户端无权读取主屏、剪贴板、未授权的通知或采集规则，也不能暂停整台手机的服务。机主可在 Manager [按绑定选择可读会话](../guide/zh/inbox.md)。Agent 不能签发证书或批准自己的续期。

**工具找不到或调用被拒时**，先确认客户端连的是哪个配对身份。只读端点的 `phone://status` 提供可用的动作类型 `available_actions`，表示至少有一个应用允许该动作。有 Manager 审批能力的手机还返回管理入口 `manager_path`。收到 `next=review_access` 时，按返回的路径核对应用或绑定。批量操作的 `stopped_at` 从 1 开始，`completed` 是已完成步数。预检发现第 2 步被禁止时，已完成步数为 0。不要自动重试。

## 会话历史与等待

先调用 `list_shared_conversations`，用同一行的 `binding_id` 和 `conversation_id` 调用 `read_shared_messages`。一个会话可能出现在多个绑定里，各自能读的起点不同。

- **查历史**时，`query` 在脱敏后的正文中按字面匹配，忽略大小写。可以传入通知时间范围 `since_ms`（含）和 `until_ms`（不含），单位为 Unix 毫秒。默认返回最新 50 条，每页最多 100 条。读取更早的消息时保留首次返回的 `snapshot_ms` 和筛选条件，把 `next_offset` 作为下一页的 `offset`。
- **从现在开始等**时，用会话列表里该会话的 `cursor` 作为起点。下面的调用会等到新捕获的正文中出现「开会」，最多等 20 秒。省略 `query` 可等任意新消息。

```json
{"binding_id":"b:…","conversation_id":"…","after_cursor":"…","query":"开会","wait_ms":20000}
```

每次用最新返回的 `cursor` 更新 `after_cursor`，保持同一会话和筛选条件。不要同时传入 `snapshot_ms` 或 `offset`。当 `has_more` 为真时先取完积压结果。单次最多等 30 秒，`wait_timed_out` 为真时可继续等到约定的截止时间。客户端退出后不会在后台提醒。

`coverage.capture_now` 说明当前监听是否可用。若 `coverage.cursor_anchor_missing` 为真，上次记录的位置已无法核对，可能有消息被清理。换证后请重新取得游标。

## 领取、读取与确认

| 顺序 | 端点和工具 | 传入内容 |
| --- | --- | --- |
| 1 | Readonly · `list_message_subscriptions` | 用 `{}` 查询本身份的绑定、可读会话和待处理数。长期任务用稳定的 `binding_id` 作为 `subscription` |
| 2 | Act · `claim_shared_messages` | 传 `subscription`。返回 `choose_conversation` 时，从返回值选择 1–8 个不同的 `conversation_ids`。`limit` 默认合计 50 条，最多 100 条。`busy` 表示已有成员领取，`empty` 表示没有工作 |
| 3 | Readonly · `pull_shared_messages` | 直接用领取结果中的 `pull_arguments` 对象作为参数。按 `coverage.gap` 提示缺口，检查 `has_more`。不带 `lease` 仅预览，没有可确认的回执 |
| 4 | Act · `ack_shared_messages` | 成功处理后，用原操作连接和会话把拉取结果中的 `ack_arguments` 对象原样作为参数。多会话的回执已组成 `batches`，必须一次提交整批 |

每次领取有效 3 分钟。原操作会话可用 `claim_shared_messages` 传 `subscription`、`lease` 和 `action`，取值为 `renew`、`release` 或 `status`。累计最长 15 分钟，手机授权也必须仍然有效。确认结果不明时先查状态，避免自动重试写入。

**未确认的工作可能再次分配。** 断线、超时、撤权或服务重启会让旧领取失效。若已经输出总结却没来得及确认，下一位仍可能读到同一批。已确认的位置会保留。Gateway 不会自行领取、定时启动 Agent 或代交回执。

## 临时申请未列出的应用

启用[按身份申请](../guide/zh/permissions.md)后，`phone://status` 的 `can_request_app_access` 为真，Act 端提供 `request_app_access`。仅为机主明确要求的应用任务发起。例如，要查看时钟并在结束时关闭副屏，可以传入以下参数。

```json
{"package":"com.android.deskclock","actions":["launch","destroy"],"reason":"查看时钟，完成后关闭测试副屏"}
```

- `launch` 必选，包含启动和查看。其他可选动作有 `tap`、`swipe`、`text`、`key`、`submit`、`destroy`。申请 `submit` 还须选择相应输入动作。用途限 120 个字符，请勿填写聊天内容和凭据。
- 批准不会自动启动应用。先核对返回的 `actions`，机主可能只批准了其中一部分。`seconds` 为剩余秒数，`null` 表示本连接断开前有效。拒绝、超时或限流后停止，不要自动重试。每个身份同时最多一条待审批操作，应用申请间隔至少 30 秒。
- 使用同一个 Act 连接和 MCP 会话调用 `manage_virtual_display`，创建时带上 `package` 和 `observe`。需要再次观察时，传 `{"op":"status","display_id":7,"package":"com.android.deskclock","observe":"tree_or_image"}`，用实际副屏编号替换 `7`。临时批准不授予 Readonly、投屏、接手或消息访问权限。

## 通过 MCP 操作副屏

只填 `package` 时，副屏按应用的桌面入口启动。Android 可能把已有的后台任务移到副屏，保留上次停留的页面。先确认当前页面，再操作其中的控件。手机主屏正在使用该应用时，副屏会拒绝启动。

创建副屏后，给每个工具传返回的 `display_id`。如果创建时指定了应用，或调用了 `launch_app`，先看 `launch.ready`。为真表示两次检查都确认目标应用在前台，具体按钮可能还没出现。为假时按 `launch.next` 调用 `wait_for` 或在原操作会话查询副屏状态，避免重复启动。

需要立即看画面时，可以把启动和第一次观察合成一次调用。比如在操作端调用 `manage_virtual_display`，传入以下参数。

```json
{"op":"create","package":"com.android.deskclock","observe":"tree_or_image"}
```

`launch_app` 和 `handoff` 的 `reopen` 也支持 `observe`。省略时只启动应用。选 `tree` 只取控件树，选 `tree_or_image` 会先取控件树，在控件不足时附一张长边最多 720 像素的 JPEG。先查看返回的 `screen` 和附图。若 `launch.observation_unavailable=true`，保留这次返回的副屏编号，稍后单独读屏，避免重复启动。

下面用 Android 时钟举例，假定副屏编号为 2。控件文字和描述随应用及系统语言变化。

| 目的 | 工具与参数示例 |
| --- | --- |
| 确认应用已在前台 | 只读 `wait_for` 传 `{"display_id":2,"condition":"foreground","package":"com.android.deskclock"}` |
| 找到按钮 | 只读 `wait_for` 传 `{"display_id":2,"selector":{"desc":"Start","enabled":true},"timeout_ms":0}` |
| 等按钮唯一且位置稳定 | 只读 `wait_for` 传 `{"display_id":2,"condition":"unique","selector":{"desc":"Start","enabled":true},"stable_ms":300}` |
| 点按并查看画面 | 操作端 `tap` 传 `{"display_id":2,"expected_package":"com.android.deskclock","selector":{"desc":"Start","enabled":true},"feedback":{"image":true}}` |

`wait_for` 默认等控件出现，也能等控件消失（`gone`）或与已知 `snapshot_id` 相比界面发生变化（`changed`）。默认等 3 秒，最大 15 秒，传 0 只查一次。检查返回的 `matched`。选择器可组合 `text`、`text_contains`、`desc`、`desc_contains`、`res_id`、`class_short` 和交互状态，各条件必须同时满足。

两个按钮同名时，`limit: 1` 只会缩短返回列表。`unique` 会统计所有匹配项，只有完整控件树中恰好匹配一个时才成立。`stable_ms` 要求连续采样时目标的内容、状态和位置保持稳定。比如页面的时钟在跳动，只要没有匹配到它，就不影响按钮的稳定性判断。此参数只适用于控件树查询。

`tap` 和 `input_text` 只接受唯一、可用的选择器目标。用快照里的 `eid` 时同时传原 `snapshot_id`。控件移动或内容变化后，重新观察再操作。

**点完如何确认结果**

点击、输入、滑动和按键均可加 `"feedback": {}` 获取变化摘要。`executed` 说明动作已经下发，`feedback.matched` 表示观察到了预期的界面状态。两者都不能保证应用已完成业务操作。若反馈超时或不可用，先核实状态，避免重复操作。

- 若想确认点击后新出现了停止按钮，传 `"feedback":{"condition":"appeared","selector":{"desc":"Stop"},"wait_ms":1200}`。若按钮早已存在，`appeared` 不成立。`gone` 则要求之前有匹配项，之后全部消失。显式指定这些条件时，应用或副屏布局改变会中止比较。
- 只看当前状态可以用 `present` 或 `unique`。给出选择器时默认用 `present`，省略选择器和条件时检查界面有没有变化。`wait_ms` 最长 2 秒，省略时只检查一次。JPEG 反馈也只采样一次。
- 点输入框时给 `tap` 加上 `"feedback":{"condition":"editor","wait_ms":700}`，一次调用就能知道能否输入。如果已经点过但没有请求反馈，用只读 `wait_for`，传 `{"display_id":2,"condition":"editor","package":"目标应用包名","timeout_ms":1000}`。检查本身不会再次点击、打字或切换键盘。

Prism 保留主屏的输入焦点。普通 Android 的[系统键盘会随顶层焦点切换](https://source.android.com/docs/core/display/multi_display/ime-support)，副屏里即使光标闪动，键盘也可能仍在服务主屏。Agent 能否写入取决于应用有没有公开可核验的编辑控件。

| `editor_state` | 下一步 |
| --- | --- |
| `focused` | 当前应用公开了可核验、已聚焦的非密码输入框。调用 `input_text` 时会重新检查它。 |
| `unverified` | 暂时找不到合格的输入框。先查看最新控件树，避免盲点。 |
| `tree_unavailable` | 无法核验输入框。停止点按。确实需要输入且返回了 `handoff` 参数时，用它[请机主在主屏操作](#请机主接手)一次。 |
| `busy` 或 `wrong_foreground` | 已有编辑正在进行，或应用尚未到前台。等状态稳定后重新观察。 |

`tap` 的检查结果在 `feedback` 里，`wait_for` 直接返回检查结果。仅凭 `tree_unavailable` 无法判断触摸是否命中。机主交还后先核对画面，已完成的操作不要再做。若返回 `next=stop`，停止本次尝试。

**输入文字**时，指定唯一的 `selector` 或 `eid`，也可以省略两者，使用该副屏上已有焦点的输入框。只允许可见、可用的非密码输入框。键盘弹出后输入框可以移动，工具仍会核对窗口、控件和输入类型。若收到 `EDITOR_CHANGED`，先重新观察。开启 `submit` 会请求输入框自身的输入法动作，应用可能只换行、移到下一项或不支持该动作。提交失败时文字可能已写入，先检查结果，避免重复输入或发送。

只要 Android 仍将输入框标为密码或声明了密码类型，即使点了「显示密码」，MCP 也会拒绝编辑，控件树会省略这个字段的文字和描述。这项保护不遮挡画面里已经显示的内容。输入密码前请使用私密接手，并在手机上完成操作。

**控件描述可能滞后。** 有些版本的时钟已经开始倒计时，按钮仍报告 `Start`。上例随点击返回一张 JPEG。若画面还在过渡，用 `get_screen_image` 再看一次，确认剩余时间是否在减少。等不到 `Stop` 时不要直接再点一次。

**网页、自绘界面和游戏**可以先调用一次 `get_screen_tree`，传 `{"display_id":2,"image_if_sparse":true}`。默认只返回控件。打开这个选项后，`tree_status` 决定是否附带一张 JPEG。

| `tree_status` | 如何继续 |
| --- | --- |
| `ready` | 有可用的编辑控件或带标识的点击目标。优先用控件操作，不附图 |
| `no_targets`、`empty` | 只有其他元素，或筛选后列表为空。检查附图 |
| `incomplete` | 返回的控件不全。检查附图，不能据此断定某个控件消失 |
| `unavailable` | Android 没提供应用根节点。只返回画面及其信息，`snapshot_id` 为空 |

`tap` 使用副屏原始像素。读图后分别按宽、高换算坐标并四舍五入，`x = 图上横坐标 × 原宽 / 图宽`，`y = 图上纵坐标 × 原高 / 图高`。原始尺寸和图片尺寸分别在 `orig_size`、`out_size` 里。例如把 992 × 1748 的副屏缩到 624 × 1100，图上 `(312, 1028)` 对应副屏 `(496, 1634)`。不要再加减气泡、状态栏或投屏工具栏的高度。控件与画面先后采集，若界面还在变化，请重新观察。受保护窗口和机主接手期间，Agent 也不能通过此选项获取画面。

未开启附图时，遇到 `SCREEN_TREE_UNAVAILABLE` 或 `SCREEN_TREE_INCOMPLETE` 可以按前台包名等待，或用 `get_screen_image` 单独读取该副屏。助手不会改读手机主屏。

**输入框看得见却无法输入时**，先看错误码。服务会在原窗口里复查一次 Android 提供的完整控件树。空列表无法证明点中了输入框。

- `NO_FOCUSED_EDITOR` 表示当前没有可验证的焦点输入框。若能看到可编辑控件，可以用它的 `eid` 或唯一选择器指定目标。
- `EDITOR_TREE_UNAVAILABLE` 表示 Android 没有提供可核验的窗口控件树。本次没有写入文字。请停止重复点击。支持手机审批时，按错误中 `handoff` 给出的参数[请机主在主屏输入](#请机主接手)。截图里的光标也无法替代焦点校验。

`input_text` 直接对已核验的编辑控件写入文字，无需等待软键盘弹出。在[已测试的 Android 17 设备](../../HANDOFF.md#微信文本输入实验归档)上，QQ 在主屏和副屏都提供了可核验的输入框。微信主屏能用键盘打字，但主屏和副屏都没有提供 MCP 可核验的编辑控件。[微信副屏文字输入适配已暂停](../../HANDOFF.md#微信文本输入实验归档)。需要输入时，已配对的 Agent 可以[请机主接手](#请机主接手)。切回副屏前先确认手机上的操作结果，避免重复发送。

**按坐标操作**时，如截图或控件树带有 `layout_id`，把它原样传给这次 `tap` 或 `swipe`。副屏实际分辨率或密度变化后，缺少标识或使用旧标识会收到 `LAYOUT_CHANGED`。请重新观察并计算坐标。

在 QQ 等受保护应用中，坐标命中多个控件、控件不可用或控件树不完整时，手机会停止这次点按。先刷新画面，能明确定位时优先用 `selector` 或 `eid`。若策略禁止「未识别点按」，`batch` 中的原始坐标点按会在执行前被拒绝，避免前面的操作改变后续坐标对应的控件。

**双击**用一次 `tap`，传 `"count":2`。例如 `{"display_id":2,"selector":{"desc":"预览图片"},"count":2}`。也支持 `eid` 和原始坐标。省略 `count` 默认单击。双击不能同时指定 `long_press_ms`，在 `batch` 里同样只占一步。

手机会在同一位置完成两次按下和抬起。若第一击后应用切走、机主接管或第二击已经太迟，服务会中断双击。收到 `GESTURE_INTERRUPTED` 时，第一击可能已经生效，请先看画面。是否支持双击由应用决定，有些控件会把双击当成两次单击。

**连续拖动**用一次 `swipe`。例如在 720 × 1280 的副屏上，先按住 320 毫秒，再左右往返两次，最后才松手。下面的坐标仅用于演示。

```json
{
  "display_id": 2,
  "x1": 130, "y1": 780,
  "via": [{"x": 600, "y": 790}, {"x": 130, "y": 795}, {"x": 590, "y": 805}],
  "x2": 130, "y2": 810,
  "hold_ms": 320, "duration_ms": 1650
}
```

- `via` 最多放 32 个中间点。默认按距离分配时间。需要变速时，给每个中间点都加上从按下算起的到达时间，如 `{"x":600,"y":790,"at_ms":650}`。从起点停留结束到终点，每段至少留 8 毫秒。
- 连续手势的总时长为 120 至 4500 毫秒，默认 300 毫秒，包含 `hold_ms`。省略中间点和起点停留，原来的直线滑动调用仍然有效。`batch` 里也能把整条路径作为一步。
- 在需要确认的应用里，机主一次审批整条路径。断线、机主接管或目标变化时，服务会尝试取消触摸。遇到 `GESTURE_INTERRUPTED` 先检查画面，已发生的动作不会回滚。

**多人同时操作**时，手机服务按副屏裁决。机主在审批期间接管，即使随后释放，旧操作也会失效。已经交给 Android 的动作可能完成。遇到 `HUMAN_ACTIVE_YIELD` 或 `VD_HUMAN_LOCKED` 请等待机主放手。遇到 `INPUT_BUSY` 或 `DISPLAY_CHANGED` 请重新读取画面。单步操作失败时可查看错误数据中的 `next` 和 `uncertain`，不要自动重试。

### 批量操作与接手

操作端 `batch` 在同一个副屏和应用内依次执行 1 至 8 步。每一步都要通过权限、限速和安全检查。每步可选择点击、滑动、输入或按键。批量操作不接受单步反馈。下面的示例在笔记应用中打开搜索框并输入文字。

```json
{"display_id":2,"expected_package":"com.example.notes","steps":[
  {"op":"tap","selector":{"res_id":"search"},"settle_ms":300},
  {"op":"input_text","selector":{"editable":true},"text":"周末"}
]}
```

遇错即停。检查 `completed` 和从 1 起算的 `stopped_at`，已完成的步骤不会回滚。若 `uncertain` 为真，先观察结果，切勿自动重放。

### 请机主接手

登录、验证或手动输入需要机主帮忙时，Agent 可以向已核验的棱镜管理发一次请求。root 与非 root 均支持。请同时更新手机服务、独立 DEX 和管理端，并确认 Manager 在线。

**如果气泡里无法打字**

先在原对话中说清楚要填好草稿，还是要在手机上完成发送。请求只接受副屏编号和预设的原因，通知不会显示密码、验证码、聊天正文或收件人。

1. 在手机通知上核对请求方，55 秒内点 **接手**。请先接手，再从手机桌面打开原应用。主屏输入全程私密，通知没有「保持投屏」选项。
2. 在主屏确认当前页面，完成输入。应用移到主屏时，原气泡会消失，接手通知会更新。Agent 继续等待，看不到主屏。
3. 隐藏私密内容，回手机桌面，在最新通知上点 **交还副屏 / Hand back**。应用还在主屏显示时会拒绝交还，回桌面后可以再点。通知不可用时，也可以在棱镜管理的请求卡片上交还。

**如果可以在气泡里完成**

接手后直接操作气泡，完成后回到原应用的普通页面，再从通知交还。接手默认私密。普通气泡接手还可以选择「接手并保持投屏」。只有手机通知和已打开的投屏窗口显示的 **6 位核对码一致**，才选择这一项。原窗口只能观看，Agent 仍无法读屏和操作。投屏断线后许可失效。处理登录、密码或验证码时请用私密接手。

**给 MCP 客户端**

- 需要主屏输入时，在操作端调用一次 `handoff`，例如 `{"op":"request_help","display_id":2,"reason":"main_screen_input"}`。气泡协助可选 `manual_input`、`login` 或 `verification`。
- 原样使用结果里的 `handoff` 参数继续调用，包括 `request_id`。`wait` 默认等 20 秒，最多 30 秒。只要状态是 `help_requested` 或 `owner_assisting`，继续等。`wait_timed_out` 只结束本轮等待。机主接手后没有倒计时。划掉通知、断开连接都不会交还副屏。
- 收到 `last_help=returned` 后，若 `next=handoff_reopen`，按返回的副屏编号和 `closed_at_ms` 调用一次 `reopen`，改用新的 `display_id`。若原副屏仍在，沿用原编号。遇到 `next=stop`、拒绝、过期或取消时停止。
- 重开后先看 `launch.ready`。若为 `false`，在只读端调用 `wait_for`，把 `condition` 设为 `foreground`，`display_id` 设为新编号，`package` 取自 `launch.package`。不要再次调用 `reopen` 或重复启动应用。
- 重开时可加 `"observe":"tree_or_image"`。若 `next=verify_owner_result`，直接核对新副屏返回的控件或附图。若只确认了前台或只拿到空树，先用 `get_screen_tree(image_if_sparse=true)` 或 `get_screen_image` 读屏，否则输入会收到 `SCREEN_REFRESH_REQUIRED`。
- **交还后先核对结果。** 看到已发送的消息就停止。若机主仅写好了草稿，必须有明确的发送指令，并确认收件人、草稿和发送按钮都正确，才能按原审批策略点一次发送。用 `feedback.image=true` 核对结果。无法确定是否发出时，请先询问机主。
- 可用 `{"op":"status","display_id":2}` 立即查看状态。只有发起连接可用 `cancel_help` 和原 `request_id` 取消尚未接受的请求。daemon 不会替已经退出的 Agent 执行操作。Gateway 报 `UPSTREAM_INTERRUPTED` 且 `uncertain=true` 时，先核实结果，不要自动重发。

**机主直接打开应用**也会使气泡消失。没有接手请求时，`on_phone` 仅表示应用被移到手机。等机主允许恢复并离开该应用，确认 `can_reopen=true` 后，才可用旧编号和 `closed_at_ms` 重新打开。只有该身份最近关闭的副屏可以恢复，且该身份不能有其他活动副屏。
