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

`ApkSignatureVerifier`（Android 签名校验）有意保留：APK 的签名证书指纹不匹配时应用在启动时退出。它原本需要手工把指纹写进源码，密钥轮换或上游合并带回别的指纹时会产出一启动就退出的 APK，现在改由 CI 同步。

`scripts/sync_apk_signature.py` 从 CI 实际签名用的 keystore 读出证书指纹，写进 `phira-android/app/src/main/java/org/flos/phirapro/ApkSignatureVerifier.java`：

- `Build Android APK`（`main.yml`）和 `Android APK`（`android.yml`，由发布流程调用）在构建前同步一次。
- 构建完成后用 `apksigner verify --print-certs` 读出 APK 实际签名证书的指纹，确认与源码里的常量一致，不一致就构建失败。
- keystore 密码只经环境变量传给 `keytool`，不会出现在命令行或日志里。
- 两个工作流都要求四项 `PHIRA_PRO_*` 签名 Secret 齐全；缺任何一项直接失败，不再产出未签名 APK。

同步上游时不需要再手工处理这个文件。
