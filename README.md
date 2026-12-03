# LilacPress

这是一个纯 Rust 的跨平台 GPUI 桌面工具（支持 macOS、Windows 和 Linux）。GPUI 负责界面和任务调度，`image` 负责图片解码和 EXIF 方向校正。`webp-lossy` 负责编码有损颜色，`image-webp` 负责编码无损 WebP 和校验输出。

## 运行

准备 Rust 工具链和当前系统的原生构建环境。macOS 使用 Xcode Command Line Tools，Windows 使用 MSVC 和 Windows SDK，Linux 构建依赖见工作流。

```bash
git clone git@github.com:tianguzhe/lilac-press.git
cd lilac-press
cargo run --locked
```

macOS 通过 GPUI 的 `runtime_shaders` 在启动时编译 Metal 着色器。

## 自动测试与打包

向 `main` 推送、提交 Pull Request 或手动运行工作流时，GitHub Actions 会在各平台运行发布模式测试和构建。完成后可在本次运行的 Artifacts 区域下载压缩包及 SHA-256 校验文件。

| 平台 | 架构 | 产物 |
| --- | --- | --- |
| macOS 14 或更新版本 | Apple Silicon、Intel | 包含 ad hoc 签名 `LilacPress.app` 的 ZIP |
| Windows | x86_64 | 包含 `lilac-press.exe` 的便携 ZIP |
| Linux | x86_64 | 基于 Ubuntu 24.04 构建的 `tar.gz` |

本地打包使用 Python 3.11 或更新版本。在 macOS 上构建发布包前先设定 `MACOSX_DEPLOYMENT_TARGET=14.0`。

```bash
cargo test --locked --release
cargo build --locked --release
python3 scripts/package.py
```

Windows PowerShell 使用 `python scripts/package.py`。Windows 发布构建需要 Windows SDK 的 `fxc.exe`，可通过 `GPUI_FXC_PATH` 指定。压缩包和校验文件写入 `dist/`。

## 功能

- 拖入图片或文件夹，也可以用文件选择器添加
- 递归扫描文件夹中的常见图片格式
- 默认跳过小于 20 KB 的图片，阈值可调整
- 自动跳过 GIF 和 Android `.9.png`
- PNG、JPEG、WebP、BMP、TIFF 等常见格式解码为 WebP
- 保留原分辨率，应用 EXIF 方向校正
- 感知压缩。暗部渐变使用近无损或无损 WebP。透明图可以单独压缩 RGB，逐像素保留 Alpha。较大的 Alpha 数据块会尝试另一种无损编码并选用更小的结果。编码后在原像素尺度抽样检查颜色偏差、暗部过渡和边缘
- 无损路径会尝试带预测器与颜色缓存的高压缩率无损编码（包含调色板与 ICC 封装）。输出更小且通过逐像素校验时才采用
- 重压已有 WebP 时，同时检查画质和体积，必要时调整编码质量再试一次。输出更小才会写入
- 多张图片并行处理，带内存配额保护、实时进度显示与中途取消
- 支持指定输出目录，点击已转换条目可在系统文件管理器中定位输出文件
- 支持原地覆盖。原文件为 WebP 时直接更新，否则在源目录写入同名 WebP 后再移除原文件。遇到同名文件冲突、压缩后体积未减小、APNG 或动态 WebP 时会跳过
- 输出文件使用临时文件和原子替换

## 感知质量

可选均衡或更小，默认为均衡。均衡从 WebP 质量 75 开始，更小从 60 开始。画质检查未通过时会分级提高编码质量。平滑渐变仍可走近无损编码，每个 RGB 通道最多改变 1 个 8 位色阶。结果列表会显示编码模式和输出体积。

## 构建说明

WebP 编解码由 Cargo 构建的 Rust 库提供。动画图片在当前版本按首帧处理，AVIF、HEIC、SVG 和部分相机 RAW 格式需要额外解码器或先转换为栅格图片。
