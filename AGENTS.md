# 项目交付约定

- 功能修改或修复通过回归验证后，默认运行 `pwsh -File .\build-release.ps1` 更新 `target/release/space-translate.exe`，并检查新版能启动。仅分析或审查时不重新构建；用户明确要求不构建时除外。
- 只交付一个 Windows x64 EXE，不生成 ZIP。保留项目内 `.cargo-target/` 的编译缓存；提交 Git 时排除缓存、构建产物和本地隐私数据。
