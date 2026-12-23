# 架构

[English](architecture.md) · [中文](architecture.zh-CN.md)

PiBot Skydive 是 Pi Bot 电脑操作里的实时部分。它能在几毫秒内察觉人的输入，用原生速度注入 Bot 自己的输入，每个事件发出前都做检查，能在后台窗口里操作，画面只采集用户授权的窗口。

## 所处位置

```
Pi Bot（Electron）
  ├── 无障碍层  ──▶ 无障碍树、元素操作、菜单
  └── UtilityProcess 里的 skydive.node
        ├── input_guard   监听、仲裁、熔断、注入、安全探针、后台动作批
        ├── capture       各平台采流、帧差、最新帧
        └── protocol      JSON 动作进，JSON 报告出
```

- 宿主在 Electron 的 UtilityProcess 里加载模块。系统把模块用到的权限算在宿主应用名下，原生代码崩溃也不会拖垮应用。
- 授权、审批、审计和界面都留在宿主里。引擎收到一份已授权进程的快照，其余一律拒绝。
- 没有这个模块时，宿主照常走原来的路径。缺模块和缺“输入监控”权限走的是同一条回退分支。

工作区有两个 crate：`skydive-core`（纯 Rust，不需要 Node 就能测试）和 `skydive-napi`（很薄的 napi-rs 绑定）。`skydive-core` 不依赖 napi。

## 设计目标

- **立刻交还。** 只有带引擎标记的事件才算 Bot 的，其余一律当作真人，正在执行的动作批马上停下。
- **发出前检查。** 每个事件都在 Rust 里对照授权、落点下的窗口和聚焦的输入框检查。被拒绝的动作什么都不发。
- **成批执行、控制节奏。** 一次决策变成一串小动作，连续执行，中间不等模型。
- **一个停止开关。** 真人输入、语音打断和宿主的停止按钮触发同一个熔断。
- **后台优先。** 能用无障碍接口做的，在后台窗口里做，不换前台应用、不动鼠标；做不到的，只为这一步借用前台。
- **以实测为准。** 性能结论都来自真机测量。

## 交还控制

### 打标的事件

引擎注入的每个事件都带一个固定标记 `0x534B_5944`（“SKYD”）。标记放得进 31 位，因为 Windows 鼠标事件的 `dwExtraInfo` 只保留低 32 位。

- **macOS：** 标记写在 `kCGEventSourceUserData`。只读监听的 `CGEventTap` 跑在自己的线程和 `CFRunLoop` 上。系统停用监听（超时或用户输入）时，以 `guard_lost` 熔断。
- **Windows：** 标记写在每个 `SendInput` 事件的 `dwExtraInfo`。`WH_MOUSE_LL` 和 `WH_KEYBOARD_LL` 跑在专用线程上，线程运行消息循环。回调超时的钩子会被 Windows 悄悄摘掉，所以看门狗对比发出的带标记事件和钩子实际看到的事件；钩子落后 500ms，就以 `guard_lost` 熔断，并重装两个钩子。
- **Linux（X11）：** XTEST 事件没有放标记的字段。每个 XTEST 事件发出前先登记；来自 XTEST 设备的 XInput2 原始事件，要么认领一条登记（500ms 过期），要么落在我们上次注入后的 100ms 内，才算我们的。物理设备，以及我们没在注入时其他程序的 XTEST 输入，都算真人。已知缺口：我们正在注入的那一刻，其他程序的 XTEST 输入会被当成我们的。

### 判定规则

不带标记的输入就是真人，包括其他软件注入的输入（远程桌面、屏幕键盘、自动化工具），因为背后通常也是人。系统自带的“已注入”标志只用于诊断。

按键、鼠标按键和滚轮立即熔断。鼠标移动在 300ms 内累计超过 4 个逻辑点才熔断，碰一下桌子不会让 Bot 停下。

### 熔断

- 熔断原因：`user_input`、`voice`、`host_stop`、`guard_lost`。
- 执行器在每个动作之前和之后都检查熔断。被熔断打断的动作算作已执行，因为它可能已经做了一部分；宿主不能把它当作没送达去重试。
- 打字中途熔断，几毫秒内停下。
- 熔断后，宿主调用 `reset()` 之前不再注入任何东西。
- 没有监听就不注入：看不到人的输入时，引擎拒绝注入。

## 每个事件发出前的安全检查

1. **落点下的应用已授权。** 对目标点做窗口命中测试（跳过浮层进程），把所属进程和授权快照比对。macOS 上，系统窗口可能铺满整个显示器却让点击穿过去，比如横幅出现时的通知中心。如果已授权应用上面只有这类窗口，引擎会问系统落点上是哪个元素：只有元素属于这个应用才放行；落在横幅上，或 250 毫秒内没有回答，都拒绝。
2. **键盘只发给已授权的前台应用**，每次检查都实时读取。macOS 上 `NSWorkspace.frontmostApplication` 是缓存值，Node 进程里永远不会刷新，所以引擎读 `GetFrontProcess`，再用该应用的 `AXFrontmost` 交叉核对。
3. **不往密码框里打字。**
   - macOS：先看 `IsSecureEventInputEnabled()`，再看焦点元素的 `AXSecureTextField`。
   - Windows：焦点元素的 UI Automation `IsPassword`。
   - Linux：AT-SPI 里焦点元素或往上 4 层父元素的角色是 `PASSWORD_TEXT`；前台是密码提示窗口也算。
   - 失败即关闭：看不到焦点时（没有无障碍总线、应用不发布无障碍信息、调用出错或超时），一律按密码框处理。
4. **宿主的停止优先。** 停止信号和熔断共用一个标志位。
5. **每次拒绝都会报告**动作序号和原因，写进宿主的审计记录。

## 后台操作

`runBackgroundBatch(pid, windowId, actions)` 对一个人没在用的应用窗口执行动作批，不换前台应用，也不动鼠标。

| | 方式 | 说明 |
|---|---|---|
| macOS | 对窗口自己的元素做无障碍操作：按下、弹出菜单、增减、滚动到可见、聚焦、写入值 | 合成的鼠标事件到不了后台窗口。快捷键和菜单命令需要前台；不开放元素的应用（如 VS Code 的编辑区）没有后台路径 |
| Windows | UI Automation 模式（Invoke、Toggle、Select、Expand、RangeValue、Scroll、Value）；RichEdit 编辑框用 `EM_REPLACESEL` | Chromium 系应用执行 UIA 动作时会跑到前台，所以只有“按一下”在后台做；右键菜单一定要前台 |
| Linux | AT-SPI 动作、Value、`Component.ScrollTo`、EditableText 并读回核对 | Firefox 网页不接受无障碍改字，读回会发现，随后把文字作为按键事件只发给这个窗口；光标停在该在的位置、前两个字符逐个在那里出现后，才发其余的 |

- 后台做不到的步骤，在发出任何输入之前报 `needs foreground`，宿主可以改用 `runBorrowedBatch`。
- `runBorrowedBatch` 把窗口切到前台，按正常的前台检查执行，再把前台应用和鼠标位置还回去；如果这一步里人接管了，就不还。人一接管，引擎马上停止争取前台。Wayland 下不支持借用。
- macOS 的附着面板（sheet，例如保存面板）有自己的窗口 id，但不在应用的窗口列表里。借用前台的步骤可以写它的 id，前提是从应用列出的某个窗口能找到它；切到前台的是那个窗口，只允许它自己的面板盖在上面。按键总是进最上面的面板：步骤写的不是它时，`borrow.sheet` 会给出它的 id。从列出的窗口找不到的面板一律拒绝。
- 后台动作批有自己的熔断：人在别处的输入不会让它停下；目标窗口被带到前台，或人在目标窗口里点了一下，才会停。
- 后台同样拒绝密码框，每个动作都重新检查授权。

## 打字

- **macOS 开着输入法时**（拼音、鼠须管、日文输入法等）：输入法会把带字符的按键收进候选框，所以引擎改用粘贴。先存下剪贴板的全部内容，把文字放进剪贴板并标为临时（剪贴板管理工具不会记录），发 ⌘V，等这一行出现在光标前面，再恢复原内容；如果这期间人自己复制了东西，就不覆盖。没看到这一行出现，批次就在这里结束，返回 `not confirmed: …`：文字可能进去了，也可能没有，宿主要先看再继续。自己绘制文字的编辑器有可能一直这样回答。如果 macOS 在读取剪贴板前会询问用户，就不粘贴，批次在输入文字之前失败。换行仍按回车键发。
- **Windows：** 中文输入法会打乱或吞掉注入的按键，所以一个批次期间关闭目标窗口的输入法，结束后再打开。每个字符单独调用一次 `SendInput`，因为新版记事本跟不上更快的输入。
- **Linux：** 键盘布局里没有的字符，按每批最多 32 个临时映射到空闲键码，等应用回应了窗口管理器的 ping 再还原（应用读到按键时才查字符，忙的时候会晚）。只用当时空着的键码，期间被别的程序改过的键码不动。借用的键码记在根窗口的一个属性里，进程在打字途中被杀掉时，下次启动会把它留下的清空。修饰键在任何出错路径上都会松开。

## 采流

| | 来源 | 过滤 |
|---|---|---|
| macOS | ScreenCaptureKit | `SCContentFilter` 只包含授权应用，浮层按窗口 ID 排除；其他应用的像素根本不进缓冲区 |
| Windows | Windows.Graphics.Capture | 每个授权窗口一路流；窗口被挡住时仍采到它自己的内容 |
| Linux（X11） | XComposite + XDamage | 每个授权窗口一路流，有变化才读回 |

- **帧差：** 有系统 dirty rects 就用，否则按分块比较。输出 `key` 关键帧、带变化区域（BGRA）的 `delta`，或在窗口最小化、隐藏、关闭时输出 `paused`。
- **快照：** `snapshot(timeoutMs)` 返回一帧比这次调用更新的画面。画面静止时系统照样送帧，这些帧就是心跳。
- **图像：** `snapshotImage({ region, maxEdge, maxBytes })` 像 `snapshot` 一样等新帧，再在工作线程上裁剪、按面积平均缩小并编成 JPEG，只有编码后的字节进入 JavaScript。先降质量（80、65、50、40），再缩尺寸（×0.75，不小于 320 像素），直到放进字节预算。授权窗口以外的像素是灰色。`coverage` 是区域里授权窗口显示出来的比例，`uniform` 表示只有一种颜色；宿主据此判断要不要换别的方式截图，比如窗口在另一个桌面空间。macOS 上区域用全局逻辑点坐标，`displayAt` 用来选要采的显示器；Windows 和 Linux 上用窗口像素坐标。
- **新进程：** 采流开始时还看不到的进程会出现在 `missingPids` 里，宿主等它有了窗口再调用 `update()`。
- **帧率：** Windows 每次合成都送一帧，所以帧先放进一个单槽缓冲，最多按设定帧率处理。

## 线程

事件监听、Windows 钩子和采流回调都跑在引擎自己的线程上，通过 napi 的 threadsafe function 把事件送回 JavaScript。阻塞调用（`runBatch`、`waitForTrip`）跑在 libuv 线程池上，不会阻塞宿主的事件循环。

## 权限

| 权限 | 用途 | 没有时 |
|---|---|---|
| 输入监控（macOS） | 监听 | `start()` 抛出 `permission denied: input monitoring`；宿主用原来的接管检测，不通过引擎注入 |
| 辅助功能（macOS 27 上叫“系统与 App 保护覆盖”） | 发送事件、读取无障碍信息 | `permissions().postEvents` 为 false，不能前台注入 |
| 录屏（macOS） | 采流 | 不能采流 |

`permissions()` 只查询，不弹窗。Windows 不需要额外权限，但未提升权限的进程既监听不到、也注入不到以管理员权限运行的窗口（UIPI），引擎会拒绝这类目标。

## 动作与报告

动作批是一个 JSON 数组。字段一律 snake_case，未知字段报错。

| `type` | 字段 | 默认值 |
|---|---|---|
| `move` | `x`、`y` | |
| `click` | `x`、`y`、`button`、`count` | `button: "left"`，`count: 1`（1～3） |
| `drag` | `from: {x, y}`、`to: {x, y}`、`button` | `button: "left"` |
| `scroll` | `x`、`y`、`dx`、`dy` | `0` |
| `key` | `key`、`modifiers: {shift, control, alt, meta}` | 全部 false |
| `type` | `text` | |
| `wait` | `ms` | 最大 60000 |

`button` 取 `left`、`right` 或 `middle`。坐标在 macOS 上是全局逻辑点，在 Windows 上是虚拟桌面的物理像素。

报告：

```json
{ "executed": 3, "total": 3, "outcome": "completed" }
{ "executed": 1, "total": 3, "outcome": "tripped", "reason": "user_input" }
{ "executed": 1, "total": 3, "outcome": "failed", "index": 1, "error": "..." }
```

## 实测性能

在 Node 里直接调模块，对一个授权窗口测量。macOS 是 Apple Silicon 真机（x64 走 Rosetta）；Windows 是 ARM64 虚拟机（x64 为仿真）；Linux 是 ARM64 虚拟机上的 Xvfb。

| | macOS arm64 | macOS x64 | Windows arm64 | Windows x64 | Linux arm64 |
|---|---|---|---|---|---|
| 真人输入到熔断 | 0.25～1.3ms | | 0.12～0.51ms | | 1.5～8ms |
| 单次点击（一个批次） | 17ms | 17ms | 15～17ms | 10～16ms | 17ms |
| 单次移动 | 8ms | 8ms | 5～8ms | 5～11ms | 8ms |
| 打字（英文 / 中文） | 约 1700 字/秒 | 约 1700 字/秒 | 约 200 字/秒 | 约 200 字/秒 | 约 105 / 97 字/秒 |
| 打字中途熔断到停下 | 2.4ms | 5ms | 3～7ms | 2～4ms | 5～8ms |
| 10 fps 采流时打字：帧/秒、CPU | 8.2、11% | 8.8、6% | 8、12% | 7、21% | 8、16% |
| 后台一步 | 30～160ms | | | | |
| 借用前台一步 | 0.3～0.5 秒 | | | | |

每个动作的数据可以用 `node scripts/bench.mjs` 复现。

## 平台限制

- **Linux：** 只支持 X11。Wayland 不允许全局监听和注入，Pi Bot 在 Wayland 下也不提供电脑操作。
- **Windows：** 坐标是物理像素；引擎线程设为 Per-Monitor DPI Aware v2，宿主要把 Electron 的 DIP 乘以所在显示器的缩放比。以管理员权限运行的窗口会被拒绝。
- **macOS：** 在 macOS 27 上发送事件需要“系统与 App 保护覆盖”，应用无法通过 API 申请，只能由人手动添加。
