# Android

Android 工程位于本目录（Kotlin，minSdk 26 / compileSdk 34，零第三方依赖）。

- 引擎：Rust `voxlink-cli` 交叉编译为 Android 可执行文件，复制到 `app/src/main/jniLibs/arm64-v8a/libvoxlink.so`，以 `ui serve --portfile ...` 子进程方式运行（不是 JNI 库）。
- 构建入口：`bash scripts/build-android.sh`（环境要求、产物与签名说明见 [`docs/development.md`](../../../../docs/development.md)）。
- 真机验收清单：[`docs/android-acceptance-checklist.md`](../../../../docs/android-acceptance-checklist.md)。