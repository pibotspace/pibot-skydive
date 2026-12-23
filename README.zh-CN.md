# PiBot Skydive

**Pi Bot 电脑操作底下的原生实时层。** 人一碰鼠标或键盘，它就立刻把控制交还；用原生速度注入带标记的输入，每个事件发出前都做安全检查；能在后台窗口里操作，不抢桌面；画面只采集用户授权的窗口。Rust 核心加 Node-API 绑定，支持 macOS、Windows 和 Linux（X11）。

[English](README.md) · [中文](README.zh-CN.md)

- **立刻交还。** 只有带本引擎标记的事件才算 Bot 的，其余一律当作真人，正在执行的动作批马上停下。macOS 上从真人按键到停下实测 0.25～0.33 毫秒。
- **安全注入。** 每个事件发出前，在 Rust 里检查：这个应用有没有授权，鼠标落点下是不是这个应用，有没有聚焦在密码框上。被拒绝时什么都不发。
- **后台优先。** 操作通过无障碍接口送进被用户应用挡在后面的窗口，耗时 30～160 毫秒，不动用户的鼠标，也不换前台应用：macOS 上点击、菜单、滑块、滚动和打字都可以；Windows 和 Linux 上取决于应用开放了什么（例如记事本、GNOME 文本编辑器里打字，Firefox 里点击、拖滑块和滚动）。做不到的步骤只为这一步借用前台（约 0.3～0.5 秒），做完把前台应用和鼠标位置还回去。
- **只看授权的窗口。** 实时采流用 ScreenCaptureKit（macOS）、Windows.Graphics.Capture（Windows）或 XComposite（Linux），只采集授权应用的窗口，并做帧差。

## 现状（2026-12-21）

| | macOS 15+ | Windows 10 2004+ | Linux（X11） |
|---|---|---|---|
| 输入守卫：监听、打标注入、熔断 | ✓ CGEventTap + CGEvent | ✓ 低级钩子 + SendInput | ✓ XInput2 + XTEST |
| 每个事件发出前的安全检查 | ✓ | ✓ | ✓（AT-SPI） |
| 后台操作与借用前台 | ✓ | ✓ UI Automation | ✓ AT-SPI |
| 实时采流 | ✓ ScreenCaptureKit | ✓ 按窗口 | ✓ 按窗口 |

真实应用测试（`scripts/app-matrix.mjs`）：macOS 上的 Safari、Chromium 和文本编辑；Windows 11 上的 Edge 和记事本（24/24）；Ubuntu 上的 Firefox 和 GNOME 文本编辑器（25/25），每项都有别的窗口挡在目标前面。Pi Bot 在 Wayland 下不提供电脑操作。

## Pi Bot 怎么用它

Pi Bot 在 Electron 的 UtilityProcess 里加载这个模块（打包版是应用里的 `native/input-guard.node`，开发版用 `PIBOT_INPUT_GUARD_MODULE` 指定），所以权限仍然记在 Pi Bot.app 名下，原生代码崩溃也不会拖垮应用。无障碍树和元素操作仍由 Pi Bot 的无障碍驱动负责，本引擎只补上必须实时的部分。没有这个模块时，Pi Bot 照常走现有路径。

```
Pi Bot（Electron 主进程 / brain）
  ├── 无障碍驱动           ──▶ 无障碍树、元素操作、菜单
  └── skydive（UtilityProcess + napi-rs）
        ├── input_guard    ──▶ 输入监听、打标注入、熔断、后台动作批
        └── capture        ──▶ 按窗口实时采流、帧差
```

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

Windows 和 Linux 上用 `WindowCapture` 按同样方式采集单个授权窗口，那里 `snapshotImage({ region })` 用的是窗口像素坐标。

JPEG 编码用的是 [`jpeg-encoder`](https://crates.io/crates/jpeg-encoder)，它部分基于 Independent JPEG Group 的工作。

动作与报告格式、权限缺失时的回退规则见 [docs/architecture.zh-CN.md](docs/architecture.zh-CN.md)。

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
                       capture（采流、帧差、最新帧）、protocol
crates/skydive-napi/   Pi Bot 加载的 Node-API 绑定
scripts/               检查脚本、真实应用测试、虚拟机工具、演示
bench/suite/           电脑操作智能体的桌面任务集
docs/                  架构文档和桌面任务集（中英文）
```

## 文档

- [架构](docs/architecture.zh-CN.md) · [Architecture](docs/architecture.md)
- [桌面任务集](docs/benchmark.zh-CN.md) · [Desktop task suite](docs/benchmark.md)
