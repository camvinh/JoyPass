# JoyPass

**English** | [简体中文](README.zh-CN.md) | [Tiếng Việt](README.vi.md)

**One keyboard and mouse for all your Windows PCs.**

JoyPass is a software KVM for PCs on the same local network. Push the mouse past the edge of one screen and it moves to the next PC. The keyboard follows. Copy on one PC and paste on another, or drag files straight across the screen edge.

It is a single `.exe` written in Rust. There is nothing to install, no account and no cloud server.

> **简体中文：** 欣越 JoyPass 让多台 Windows 电脑共用一套鼠标和键盘。鼠标移出屏幕边缘就进入相邻的电脑，剪贴板和拖放也能跨电脑使用。[阅读中文说明](README.zh-CN.md)
>
> **Tiếng Việt:** JoyPass giúp nhiều máy tính Windows dùng chung một bộ bàn phím và chuột. Đưa chuột qua mép màn hình là sang máy bên cạnh; sao chép, dán và kéo thả cũng dùng được giữa các máy. [Đọc bản tiếng Việt](README.vi.md)

## Features

- **Edge switching.** Arrange up to 16 PCs, with up to 8 screens each, to match your desk.
- **Shared clipboard.** Text, rich text, web content, images, files and folders.
- **Drag across PCs.** Drag content past the screen edge and drop it on the other PC.
- **Switch by looking (experimental, optional).** A webcam detects which PC you are facing and moves the keyboard and mouse there. The picture is processed on that PC only. It is not saved or sent.
- **Encrypted.** Input, clipboard and files are encrypted with the Noise protocol (`NNpsk0`, X25519, ChaCha20-Poly1305). A PC cannot connect without the pairing code.
- **Handles short stalls.** Keys are released after 2.5 seconds without a response, and control returns to the main PC after 5 seconds. JoyPass then reconnects by itself.
- **Six interface languages.** English, Simplified Chinese, Traditional Chinese, Japanese, Korean and Vietnamese.

## Quick start

All PCs must be on the same local network.

1. Download `joypass.exe` from [Releases](https://github.com/camvinh/JoyPass/releases/latest) and copy it to each PC. You can also [build it yourself](#build).
2. Open it on the PC that has the keyboard and mouse. Choose **Yes, control others from here**. This is the main PC.
3. If Windows Firewall asks, click **Allow**. Other PCs cannot connect without this.
4. Open it on each other PC. Choose **No, let it be controlled**, then enter the pairing code shown on the main PC.
5. On the main PC, drag the screens to match their real positions.

Press `Ctrl+Alt+Home` at any time to bring the keyboard and mouse back to the main PC.

Closing the window keeps JoyPass in the notification area. To quit, right-click its icon and click **Exit**.

## Switch by looking

This feature is off by default and needs JoyPass 0.7 or later on the main PC. At least one PC needs a webcam.

1. On the main PC, open the **Switch by looking** settings and turn on **Look at a PC to switch to it**.
2. On each PC with a webcam, turn on **Use this PC's camera**.
3. Click **Record** and follow the sounds to record the direction of each screen that needs it.

It follows the direction of your head, not only your eyes. It may confuse screens that are very close together. It is not recommended when several people share the PCs.

## Limits

- **Administrator windows.** To use them, turn on **Run as administrator** on both PCs and restart JoyPass. It is on by default. Dragged content cannot be dropped into administrator windows.
- **Lock screen and UAC prompts.** Not controllable by default. An option on the controlled PC installs a system service that allows it. Turn the option off before you delete JoyPass, or the service stays on the PC.
- `Ctrl+Alt+Del` and `Win+L` cannot be forwarded.
- Files up to 200 MB in total are sent in advance. Larger files are sent when you paste or drop them, and only some programs, such as File Explorer, accept them.
- Log messages and code comments are in Chinese.

## Security

- All PCs share one pairing code. Anyone who has it can pretend to be the main PC, or pretend to be a controlled PC and receive what you type. Keep it like a password and connect only PCs you trust.
- If the code may have leaked, click **New code** on the main PC. The old code stops working at once.
- When JoyPass runs as administrator, the paired main PC can also operate administrator windows. An ordinary program on that PC that changes the JoyPass settings or folder might use it to gain administrator rights. Turn off **Run as administrator** if you do not need it.
- With the lock screen option on, whoever controls the main PC can type on the lock screen and click **Yes** in UAC prompts.
- The settings file `%APPDATA%\JoyPass\config.json` contains the pairing code. Remove the code before you share this file.
- The log does not record keystrokes.
- JoyPass uses TCP 24850 for connections and UDP 24850 for discovery. Only the main PC needs to allow them.

## Build

You need Windows and Rust. Visual Studio is not required.

```powershell
rustup toolchain install stable-x86_64-pc-windows-gnu --component llvm-tools
rustup override set stable-x86_64-pc-windows-gnu
```

The build needs `llvm-dlltool.exe`, which is a renamed copy of `llvm-ar.exe`:

```powershell
Copy-Item "$(rustc --print sysroot)\lib\rustlib\x86_64-pc-windows-gnu\bin\llvm-ar.exe" "$env:USERPROFILE\.cargo\bin\llvm-dlltool.exe"
```

```powershell
cargo build --release
```

The result is `target\release\joypass.exe`. To run the tests:

```powershell
cargo test
```

The [Chinese README](README.zh-CN.md) has the full manual, the live test tools and an overview of the source files.

## License

JoyPass is released under the [MIT License](LICENSE).

The embedded face models have their own licenses: YuNet (MIT) and MediaPipe face landmarks (Apache 2.0). See [assets/gaze/LICENSES.txt](assets/gaze/LICENSES.txt).
