# 在本机测试投屏

`virtual-phone` 在电脑上实现手机一侧的无账号投屏会话。客户端沿用现有的 Lyra 控制通道和 Wi-Fi Display 接收端。视频来自内置测试画面或 Android 模拟器的 `screenrecord`，无需安装手机端应用或登录小米账号。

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

## 使用 Android 模拟器

先启动并解锁一个可丢弃的 Android 虚拟设备（AVD）。确保 `adb` 可用，使用 `adb devices` 中的具体序列号。模拟器需提供 `ro.boot.qemu.avd_name`、当前显示尺寸和 H.264 录屏能力。

```sh
adb devices
cargo run --locked -p mc-daemon --example virtual-phone -- --adb emulator-5554
```

连接方式与内置画面相同。示例只接受经过检查的本机模拟器序列号，并根据 AVD 名称生成稳定的设备 ID。开始播放时才会启动录屏。旋转屏幕或请求关键帧会重启录屏，期间画面可能短暂停顿。点击和单指滑动在松开时执行，另外支持滚轮、主页、返回、最近任务、Android 按键以及有限的 ASCII 文本。内置画面收到输入后切换到下一帧。

所有监听端口仅绑定 `127.0.0.1`，一次接受一个无账号客户端。本机其他进程也能请求连接并操作模拟器，请使用不含个人数据的测试环境。按 Ctrl+C 停止服务。示例不提供账号配对、音频、多点触控、剪贴板、文件传输或摄像头。

## macOS 本机发现

在启动命令末尾加上 `--bonjour` 启用本机发布，然后在第二个终端运行下面的查询。两个模式均支持此选项。

```sh
cargo run --locked -p mc-daemon --example virtual-phone -- --discover
```

发布与查找均使用系统 `dns-sd -lo`。查询会验证本机接口、IPv4 回环地址、设备 ID 和无账号标记，并从 `AppData` 取出实际连接端口。普通局域网扫描不会显示这些服务。将查询输出的地址传给上面的客户端即可。

## 回归测试

```sh
cargo test --locked -p mc-daemon --example virtual-phone
```

常规测试使用本机套接字，覆盖加密控制、UDP 和 TCP 交错传输、关键帧请求、输入与重连。macOS 还验证本机发布、解析和撤销。以下可选测试会在已解锁、自动旋转且竖屏的测试 AVD 上打开设置，切换横竖屏，再通过投屏客户端返回主页。

```sh
MCL_TEST_AVD=emulator-5554 cargo test --locked -p mc-daemon --example virtual-phone live_video_rotation_and_home -- --ignored
```
