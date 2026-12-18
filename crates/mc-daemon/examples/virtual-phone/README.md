# 在本机测试投屏

`virtual-phone` 在电脑上实现手机一侧的无账号投屏会话。客户端沿用现有的 Lyra 控制通道和 Wi-Fi Display 接收端。支持内置测试画面和 Android 模拟器的主屏幕，无需安装手机端应用或登录小米账号。

## 快速开始

在仓库根目录运行以下命令。内置画面由两张独立的 H.264 关键帧组成，包含中英文和移动的滑块。这个模式无需 Android SDK。

```sh
cargo run --locked -p mc-daemon --example virtual-phone -- --fixture
```

保留这个进程，在另一个终端使用它打印的实际地址。以下命令中的 `PORT` 代表每次启动时分配的 UDP 端口。

```sh
cargo run --locked -p mc-daemon --bin mcl -- native-mirror --no-account --to 127.0.0.1:PORT --seconds 10
```

日志中的 `WFD first frame H264 key=true` 表示客户端已经收到首个关键帧。macOS 上也可以打开原生窗口查看画面。

```sh
cargo build --locked -p mc-ffi
MC_FFI_LIB_DIR="$PWD/target/debug" swift run --package-path macos/MiConnectLite MiConnectMirror --no-account --target 127.0.0.1:PORT
```

## 连接已运行的 Android 模拟器

在 macOS 或 Windows 上，选择一个已启动、已解锁且允许本机 gRPC 访问的测试 AVD。用它的控制台端口替换下例中的 `5554`。连接客户端的步骤与内置画面相同。

```sh
cargo run --release --locked -p mc-daemon --example virtual-phone -- --grpc emulator-5554
```

示例从 Android SDK 的 `avd/running` 目录匹配唯一的控制台端口，使用该实例登记的回环端口与令牌。仅支持 SDK 本机令牌认证。若找不到登记信息、端口重复、认证失败或方法受限，请检查所选 AVD 的运行方式和权限。部分 Android Studio 实例只授权特定客户端。请勿关闭认证或复制令牌。示例不会启动、重配或关闭 AVD，也不会自动切换到其他实例或 ADB。

- **视频流**从 `streamScreenshot` 读取主屏幕的 RGBA 帧，要求宽高均为偶数。macOS 使用 VideoToolbox，Windows 使用 Media Foundation。按最新画面编码 H.264，最高 30 帧/秒。客户端请求刷新时可从静止画面生成关键帧。模拟器传感器报告方向变化后，示例会更新画面尺寸并重建编码器。单独修改 Android 的屏幕旋转锁定设置可能不会改变截图方向。
- 客户端接受 LPCM 时，**音频流**从 `streamAudio` 读取 48 kHz 双声道 16 位 PCM。静音时不阻塞视频。若模拟器拒绝音频访问，会打印错误并继续投屏。
- **输入通道**转发触点及其 ID、鼠标、滚轮、导航键、常用 Android 按键、组合键和文本。文本输入取决于模拟器的键盘布局，部分非 ASCII 字符可能无法输入。切换方向或断开时尝试释放仍按下的触点和按键。

所有监听端口仅绑定 `127.0.0.1`，一次接受一个无账号客户端。本机其他进程也能请求连接并操作模拟器，请使用不含个人数据的测试环境。按 Ctrl+C 停止服务。测试范围仅限主屏幕投屏，不包括账号配对、剪贴板、文件传输或摄像头。

### ADB 兼容模式

若需对照录屏行为，确保 `adb` 可用并明确指定模拟器。两种方式根据相同的 AVD 名称生成设备 ID，请勿同时发布同一实例。

```sh
adb devices
cargo run --locked -p mc-daemon --example virtual-phone -- --adb emulator-5554
```

ADB 路径使用 `screenrecord`。旋转或请求关键帧时重启录屏。仅支持视频、松开时执行的单指点击和滑动、滚轮、导航键、Android 按键与部分 ASCII 文本。内置画面收到输入后切换到下一帧。

## macOS 本机发现

在启动命令末尾加上 `--bonjour` 启用本机发布，然后在第二个终端运行下面的查询。三种模式均支持此选项。

```sh
cargo run --locked -p mc-daemon --example virtual-phone -- --discover
```

发布与查找均使用系统 `dns-sd -lo`。查询会验证本机接口、IPv4 回环地址、设备 ID 和无账号标记，并从 `AppData` 取出实际连接端口。普通局域网扫描不会显示这些服务。将查询输出的地址传给上面的客户端即可。

## 回归测试

```sh
cargo test --locked -p mc-daemon --example virtual-phone
```

常规测试使用本机套接字，覆盖加密控制、UDP 和 TCP 交错传输、音频协商、时间戳、输入与重连。macOS 和 Windows 还使用系统解码器验证初始关键帧与请求的关键帧。macOS 另测本机发布、解析和撤销。

以下可选测试共用一个可丢弃的测试 AVD，需串行运行。测试使用 `adb` 设置场景并核对 Android 状态。请先解锁设备并启用自动旋转，保持竖屏。gRPC 测试还需要可搜索的系统设置、可播放本地音频的应用和非零媒体音量。默认使用系统自带的 `CetiAlpha.ogg`，可用 `MCL_TEST_AUDIO_URI` 指定另一个 `content://media/internal/audio/media/<数字>` 音频条目。

```sh
MCL_TEST_AVD=emulator-5554 cargo test --locked -p mc-daemon --example virtual-phone -- --ignored --test-threads=1
```

在 PowerShell 中先运行 `$env:MCL_TEST_AVD = "emulator-5554"`，再运行上面的 `cargo test` 命令。测试会打开设置、旋转屏幕、操作主页和播放提示音，并在重连后验证输入。
