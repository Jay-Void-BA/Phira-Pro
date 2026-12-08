# 同步上游并移除激活门禁

本分支已移除上游的启动激活门禁（`phira/src/license*`）。上游更新后按下面流程同步，不需要本地编译，全部由 CI 完成。

## 自动同步

`.github/workflows/sync-upstream.yml` 每天运行一次，也可以手动触发：

1. 把 `upstream/main` 合并进 `main`，冲突时保留本分支一侧。
2. 运行 `scripts/strip_activation_gate.py`：删除门禁文件（也处理上游修改了已删除文件造成的冲突），再检查是否还有引用。
3. 检查通过才提交并推送，然后触发 `Build Android APK`。

## 检查失败时

脚本会列出上游新增的引用位置，例如 `phira/src/xxx.rs:42: ... crate::license::...`。删掉这些调用后提交即可，之后每次构建都会再次检查。

`Build Android APK` 构建前也会运行 `python3 scripts/strip_activation_gate.py --check`，门禁一旦回到代码里，构建会直接失败。

## 保留项

`ApkSignatureVerifier`（Android 签名校验）有意保留，签名证书 SHA-256 已换成自己的。同步时冲突以本分支为准，不会被上游覆盖。
