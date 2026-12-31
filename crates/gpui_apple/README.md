# Luma 的 GPUI Apple 后端

来源为 [Zed Industries GPUI 72729192](https://github.com/zed-industries/gpui/tree/72729192efec27c9f1072f5fba3c272dc38ee2fa/crates/gpui_apple)，使用 [Apache 2.0](LICENSE-APACHE) 许可。清单沿用该版本原有依赖，在 Luma 的 Cargo 工作区内解析。原来的许可软链接改为相同内容的普通文件。测试用的单字形字体来自同一版本的 `crates/gpui/test_fonts/GpuiTestColor.ttf`，仅在单元测试中使用。

Luma 通过 [Cargo 的 patch 机制](https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html) 使窗口和主程序使用同一份后端。参考 [Apple 的 Metal 长寿命对象建议](https://developer.apple.com/library/archive/documentation/3DDrawing/Conceptual/MTLBestPracticesGuide/PersistentObjects.html)，macOS 在通过单实例检查后并行准备不可变的图形管线，窗口按设备身份复用。每次开窗重新选择设备。设备改变会替换缓存，老窗口继续持有各自的引用。窗口独立创建图层、图集、命令队列、深度纹理及视频纹理缓存。预热失败时首次构造窗口会重试。iOS 仍按窗口串行创建。

## 跟进上游

上游构建脚本用相邻的 GPUI 源码生成着色器头文件。路径补丁与 Git 依赖在不同源码树，因此将上游生成的文件保存在 `src/scene.h`。当前 SHA-256 为 `e67b230e380f054226475c0813100a5c924e58771440da77b048a9c5e96b84cf`。构建时核对根锁文件中的完整提交号，避免混用新旧场景布局。

1. 在独立的目标 GPUI 源码目录用未修改的清单和构建脚本运行 `cargo build --locked -p gpui_apple`。取该构建输出目录的 `scene.h`，复核 Metal、Rust 类型布局和测试字体。
2. 同步该版本的 Apple 后端、许可和清单，逐项重放本地修改。更新根依赖、锁文件、`build.rs` 中的版本、头文件校验值及来源。
3. 确认 `cargo tree --locked -i gpui_apple` 只解析到一份后端。执行 `cargo test --locked -p gpui_apple --lib --features font-kit,test-support` 及加上 `runtime_shaders` 的变体，然后在 macOS 上验证真实窗口和首帧。

如需回退，连同桌面入口的预热调用、路径补丁、工作区成员、锁文件和 corgi 构建输入一起撤销。用户设置和工作区数据无需变更。
