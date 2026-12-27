# PiBot Skydive

**开源的电脑操作（computer use）引擎，给 AI 智能体用，用 Rust 编写。** 智能体可以在真实桌面上点击、打字、滚动和看画面，人同时照常用电脑。人一碰鼠标或键盘，它就立刻把控制交还；用原生速度注入带标记的输入，每个事件发出前都做安全检查；能在后台窗口里操作，不抢桌面；画面只采集用户授权的窗口。Rust 核心支持 macOS、Windows 和 Linux（X11）；Rust 和 Node.js 可以直接用，其他语言通过一个收发 JSON 的小程序接入。它为 Pi Bot 而写，但不依赖 Pi Bot。

[English](README.md) · [中文](README.zh-CN.md)

![Pi Bot 在邮件应用里读信、回信，发送前先问，说停就停](docs/assets/pi-bot-demo.gif)

*[Pi Bot](https://github.com/pibotspace/PiBot) 是使用这个引擎的桌面应用。真实录屏，邮件内容是虚构的，等待和部分审批步骤已剪掉。*

- **立刻交还。** 只有带本引擎标记的事件才算 Bot 的，其余一律当作真人，正在执行的动作批马上停下。macOS 上从真人按键到停下实测 0.25～0.33 毫秒。
- **安全注入。** 每个事件发出前，在 Rust 里检查：这个应用有没有授权，鼠标落点下是不是这个应用，有没有聚焦在密码框上。被拒绝时什么都不发。
- **后台优先。** 操作通过无障碍接口送进被用户应用挡在后面的窗口，耗时 30～160 毫秒，不动用户的鼠标，也不换前台应用：macOS 上点击、菜单、滑块、滚动和打字都可以；Windows 和 Linux 上取决于应用开放了什么（例如记事本、GNOME 文本编辑器里打字，Firefox 里点击、拖滑块和滚动）。做不到的步骤只为这一步借用前台（约 0.3～0.5 秒），做完把前台应用和鼠标位置还回去。
- **只看授权的窗口。** 实时采流用 ScreenCaptureKit（macOS）、Windows.Graphics.Capture（Windows）或 XComposite（Linux），只采集授权应用的窗口，并做帧差。

## 一分钟试用

下面用的是 Apple 芯片的 Mac 和 Node.js，其他系统的文件在[发布页](https://github.com/pibotspace/pibot-skydive/releases)。这个例子只监听，不会点击或打字。

```bash
curl -L -o skydive.node https://github.com/pibotspace/pibot-skydive/releases/latest/download/skydive-darwin-arm64.node
```

```js
// try.cjs
const { InputGuardEngine, permissions } = require("./skydive.node");

console.log(permissions());
const engine = new InputGuardEngine([]);
engine.start();
console.log("Listening. Move your mouse or press a key.");
engine.waitForTrip(20000).then((reason) => {
  console.log("Stopped by:", reason);
  engine.stop();
});
```

运行 `node try.cjs`，然后动一下鼠标，会打印 `Stopped by: user_input`。macOS 需要给终端打开“输入监控”权限（系统设置 › 隐私与安全性）。要让智能体真正操作，请看[在你的项目里使用](#在你的项目里使用)。

## 现状（2026-12-21）

| | macOS 15+ | Windows 10 2004+ | Linux（X11） |
|---|---|---|---|
| 输入守卫：监听、打标注入、熔断 | ✓ CGEventTap + CGEvent | ✓ 低级钩子 + SendInput | ✓ XInput2 + XTEST |
| 每个事件发出前的安全检查 | ✓ | ✓ | ✓（AT-SPI） |
| 后台操作与借用前台 | ✓ | ✓ UI Automation | ✓ AT-SPI |
| 实时采流 | ✓ ScreenCaptureKit | ✓ 按窗口 | ✓ 按窗口 |

真实应用测试（`scripts/app-matrix.mjs`）：macOS 上的 Safari、Chromium 和文本编辑；Windows 11 上的 Edge 和记事本（24/24）；Ubuntu 上的 Firefox 和 GNOME 文本编辑器（25/25），每项都有别的窗口挡在目标前面。同一脚本也在 macOS 上用 `skydive` 程序跑过：Safari 在后台，文本编辑在前台。不支持 Wayland。

macOS 上的已知限制：前台是没有打开窗口的访达时，借用前台之后无法把前台还给它，报告会如实说明（`borrow.restored` 为 false）。

## 在你的项目里使用

| 你的宿主程序用什么写 | 接入方式 |
|---|---|
| Rust | 直接用 `skydive-core`，不需要 Node |
| JavaScript 或 TypeScript（Node.js、Electron） | `skydive.node` 模块 |
| Python、Go、Swift、C#、Java 等其他语言 | `skydive` 程序，每行一条 JSON，不需要 Node.js |

只有 Node.js 模块需要 Node.js。它在 macOS、Windows x64 和 Linux x64 上编译好的文件在[发布页](https://github.com/pibotspace/pibot-skydive/releases)。目前没有发布到 crates.io 或 npm；1.0 之前接口还可能变，请固定到某个提交。从源码编译需要 Rust 1.85 或更新版本。

### Rust

```toml
[dependencies]
skydive-core = { git = "https://github.com/pibotspace/pibot-skydive", rev = "<提交号>" }
```

[`guarded_batch.rs`](crates/skydive-core/examples/guarded_batch.rs) 是一个完整的程序，包含授权、监听、动作批和报告。运行：`cargo run -p skydive-core --example guarded_batch`。多数宿主只需要 `engine::Engine`；它的各个部件（熔断、注入、安全探针）在 `input_guard` 里。

### Node.js 和 Electron

```bash
cargo build --release -p skydive-napi
cp target/release/libskydive_napi.dylib skydive.node    # macOS
cp target/release/libskydive_napi.so skydive.node       # Linux
copy target\release\skydive_napi.dll skydive.node       # Windows
```

用 `require` 加载 `skydive.node`，接口见下面的 [JavaScript 接口](#javascript-接口)。在 Electron 里请放进 UtilityProcess，不要放在主进程。

### 其他语言

```bash
cargo build --release -p skydive-cli    # target/release/skydive，Windows 上是 skydive.exe
```

把这个程序作为子进程启动，往它的标准输入每行写一个请求，从标准输出每行读一个回答。如果你有自己的浮层窗口，把它们的进程号作为启动参数。

```
→ {"id":1,"method":"start"}
← {"id":1,"result":null}
→ {"id":2,"method":"setGrantedPids","params":[[4242]]}
← {"id":2,"result":null}
→ {"id":3,"method":"runBatch","params":[[{"type":"click","x":100,"y":200}]]}
← {"id":3,"result":{"executed":1,"total":1,"outcome":"completed"}}
```

它包含 [JavaScript 接口](#javascript-接口)的全部调用，名称、参数和回答都相同。只有三处不同，因为一行 JSON 装不下：

- 动作、报告和后台动作批所指的元素直接写成 JSON，不是文本。
- 采流用编号代替对象。`startCapture(options, frames)` 在 `session` 里返回编号，`captureInfo`、`updateCapture`、`snapshot`、`snapshotImage` 和 `stopCapture` 的第一个参数就是它。`frames` 为 true 时，每一帧单独占一行，没有 `id`：`{"event":"frame","session":1,"kind":"delta","width":…,"height":…,"regions":[…]}`。
- 像素和图片（`data`）用 Base64。

动作批和其他要等待的调用可以同时进行，所以动作批还在跑时可以用 `trip` 让它停下；回答按 `id` 对应。标准输入一关闭，程序就退出，不会比宿主活得更久。[`client.py`](examples/client.py) 是只用 Python 标准库写的客户端，很容易改写成别的语言：

```bash
python3 examples/client.py target/release/skydive
```

### 宿主程序要负责的事

- **授权应用。** 引擎一开始没有任何授权，一律拒绝。只传入用户允许的进程。引擎不会去问用户，征求同意是宿主的事。
- **该停就停。** 收到 `tripped` 后，不要自己调用 `reset()` 接着做：用户已经接手了。等用户交还控制再重新武装。
- **看报告，也看结果。** `completed` 只表示事件已送达，不代表应用做到了你要的事。告诉用户“完成”之前，先看一眼窗口。
- **报上自己的浮层。** 把你自己的光标、高亮框窗口的进程号传进来，否则它们会被当成挡住目标的窗口。
- **放在单独的进程里，** 原生代码崩溃就不会拖垮你的应用。
- **注意 macOS 权限。** “输入监控”“辅助功能”和“屏幕录制”通常记在启动这个进程的应用名下：打包后是你的应用，开发时是终端。见[权限](docs/architecture.zh-CN.md#权限)。
- **坐标别用错。** macOS 用全局逻辑点，Windows 和 X11 用虚拟桌面的物理像素。

## JavaScript 接口

```js
const { InputGuardEngine, backgroundWindows, permissions } = require("./skydive.node");

permissions();                          // { inputMonitoring, postEvents }；只查询，不弹窗
const engine = new InputGuardEngine(overlayPids); // 这些进程的窗口不参与命中测试（如 Bot 浮层）
engine.start();                         // 开始监听；没有“输入监控”权限会抛错
engine.setGrantedPids([pid]);           // 其他进程一律拒绝

// 前台动作批：带标记的事件，逐个检查。
await engine.runBatch(JSON.stringify([
  { type: "click", x: 100, y: 200 },
  { type: "type", text: "hello" },
  { type: "key", key: "Enter" },
]));                                    // JSON：{ executed, total, outcome: "completed" | "tripped" | "failed", ... }

// 后台动作批，送进指定窗口：不碰前台应用，也不动鼠标。
const [win] = backgroundWindows(pid);   // [{ id, title, frame, content }]
await engine.runBackgroundBatch(pid, win.id, actionsJson);

// 最后手段：为这一批把窗口切到前台，做完把前台和鼠标还回去。
await engine.runBorrowedBatch(pid, win.id, actionsJson);

await engine.waitForTrip(30000);        // "user_input" | "voice" | "host_stop"；超时返回 null
// 另一个程序（例如驱动）替你发送输入时，前后各调一次（Windows、Linux）：这些输入不算人在操作，
// 真实的鼠标和键盘照样算。
engine.beginOwnInput(5000);             // 没调下一句，5 秒后也会自动结束
engine.endOwnInput();

engine.trip("voice");                   // 语音打断用同一个熔断
engine.reset();                         // 停下之后由宿主重新武装
engine.stop();
```

采流：

```js
const { CaptureSession, screenCapturePermission } = require("./skydive.node");

const session = CaptureSession.start({ pids: [pid], fps: 10 }, (frame) => {
  // frame.kind："key" | "delta" | "paused"；frame.regions：[{ x, y, width, height, data }]（BGRA）
});
await session.snapshot(500);            // 拿一帧比这次调用更新的画面
// 同上，但按区域（全局点坐标）裁剪、缩小，并在 JS 线程之外编成 JPEG：
const img = await session.snapshotImage({ region: windowFrame, maxEdge: 1568, maxBytes: 800 * 1024 });
// img: { width, height, mimeType: "image/jpeg", data: Buffer, region, coverage, uniform, quality }
session.update([pid, otherPid]);        // 授权变化时换过滤条件，不重启采流
session.stop();
```

模块的其他调用：

```js
await setSoundOutput({ volume: 40 });   // { before, after }，各是 { name, volume, muted }
await soundOutput();                    // 当前默认的声音输出
// macOS：窗口里密码框的位置，宿主可以据此不保存这些内容
await secureFrames(pid, { id: win.id }, 5000, 200);     // 最多 5000 个节点、200 毫秒
```

Windows 和 Linux 上用 `WindowCapture` 按同样方式采集单个授权窗口，那里 `snapshotImage({ region })` 用的是窗口像素坐标。

JPEG 编码用的是 [`jpeg-encoder`](https://crates.io/crates/jpeg-encoder)，它部分基于 Independent JPEG Group 的工作。

动作与报告格式、权限缺失时的回退规则见 [docs/architecture.zh-CN.md](docs/architecture.zh-CN.md)。

## 宿主示例：Pi Bot

Pi Bot 在 Electron 的 UtilityProcess 里加载这个模块（打包版是应用里的 `native/input-guard.node`，开发版用 `PIBOT_INPUT_GUARD_MODULE` 指定），所以权限仍然记在 Pi Bot.app 名下，原生代码崩溃也不会拖垮应用。无障碍树和元素操作仍由 Pi Bot 的无障碍驱动负责，本引擎只补上必须实时的部分。没有这个模块时，Pi Bot 照常走现有路径。

```
Pi Bot（Electron 主进程 / brain）
  ├── 无障碍驱动           ──▶ 无障碍树、元素操作、菜单
  └── skydive（UtilityProcess + napi-rs）
        ├── input_guard    ──▶ 输入监听、打标注入、熔断、后台动作批
        └── capture        ──▶ 按窗口实时采流、帧差
```

## 构建与检查

```bash
bash scripts/check.sh            # fmt、零警告构建、clippy、全部测试、Node 冒烟测试
bash scripts/check-windows.sh    # 用 cargo-xwin 交叉编译，在 Parallels 的 Windows 虚拟机里运行
bash scripts/check-linux.sh      # 用 cargo-zigbuild 交叉编译，在 Parallels 的 Linux 虚拟机里运行
node scripts/app-matrix.mjs <skydive.node 路径> safari chromium textedit   # 真实应用（macOS）
bash scripts/check-apps-vm.sh windows|linux                               # 虚拟机里的真实应用
node bench/suite/run.mjs --dry-run                                        # 桌面任务集，不碰界面
```

虚拟机检查和 `app-matrix.mjs` 会占用所在机器的桌面：运行时不要碰键鼠，并请用一次性的测试虚拟机。`check-linux.sh`、`check-apps-vm.sh` 和记事本目标要求把 `SKYDIVE_THROWAWAY_VM` 设为那台机器的主机名，否则拒绝运行。

macOS 端到端测试需要给终端授予“输入监控”；在 macOS 27.3 上发送合成事件还需要 “System & App Protection Override”。

## 目录结构

```
crates/skydive-core/   Rust 核心：input_guard（熔断、仲裁、注入、后台操作、安全探针）、
                       capture（采流、帧差、最新帧）、levels（音量）、protocol，
                       以及把它们收在一个对象里的 engine
crates/skydive-napi/   Node-API 绑定（skydive.node）
crates/skydive-cli/    skydive 程序：按行收发 JSON，供其他语言的宿主使用
examples/              Python 客户端
scripts/               检查脚本、真实应用测试、虚拟机工具、演示
bench/suite/           电脑操作智能体的桌面任务集
docs/                  架构文档和桌面任务集（中英文）
```

## 文档

- [架构](docs/architecture.zh-CN.md) · [Architecture](docs/architecture.md)
- [桌面任务集](docs/benchmark.zh-CN.md) · [Desktop task suite](docs/benchmark.md)

## 许可

[Apache License 2.0](LICENSE)。发布页上每个编译好的文件都附有其中第三方代码的许可说明。
