# 同步上游并移除激活门禁

本仓库已移除上游的启动激活门禁（`phira/src/license*`）。上游更新后按下面流程同步，不需要本地编译，全部由 CI 完成。

## 自动同步

`.github/workflows/sync-upstream.yml` 每天运行一次，也可以手动触发：

1. 把 `upstream/main` 合并进 `main`，冲突时保留本仓库一侧。
2. 运行 `scripts/strip_activation_gate.py`：删除门禁文件（也处理上游修改了已删除文件造成的冲突），再检查是否还有引用。
3. 检查通过才提交并推送，然后触发 `Build Android APK`。

## 检查失败时

脚本会列出上游新增的引用位置，例如 `phira/src/xxx.rs:42: ... crate::license::...`。删掉这些调用后提交即可，之后每次构建都会再次检查。

脚本识别的引入形式不止上游现在用的写法：`mod license`（任意可见性）、`use crate::license`、`#[path = "license.rs"]`、`include!("license.rs")`、`tl_file!("license" ...)` 都会被拦下。

## 两道检查

每个出产物的平台都做两次检查，源码检查和产物检查都通过才算合格：

| 平台 | 工作流 | 源码检查（编译前） | 产物检查（打包后） |
|---|---|---|---|
| Android（日常） | `main.yml` | ✅ | ✅ APK |
| Android（发布） | `android.yml` | ✅ | ✅ APK |
| iOS | `ios.yml` | ✅ | ✅ IPA |
| iOS 诊断预发布 | `ios-prerelease.yml` | ✅ | ✅（经 `ios.yml`） |
| 桌面 | `desktop.yml` | ✅ | ✅ ZIP |

产物检查用 `python3 scripts/strip_activation_gate.py --artifact <包>`：直接扫编译出来的二进制和 dex 里的门禁字符串（`pro-authorization.json`、`/api/v1/license`、`pro.phira.license`、`device-key-v1` 等）。源码扫描只能发现它建模过的引入路径，产物扫描兜住剩下的情况——包括上游把门禁塞进不会经过源码扫描的构建步骤。

iOS 侧没有独立的校验代码：门禁逻辑都在共享的 Rust 库里，所以 iOS 的保障来自同一套源码检查加上 IPA 的产物扫描。

## 保留项

`ApkSignatureVerifier`（Android 签名校验）有意保留：APK 的签名证书指纹不匹配时应用在启动时退出。它原本需要手工把指纹写进源码，密钥轮换或上游合并带回别的指纹时会产出一启动就退出的 APK，现在改由 CI 同步。

`scripts/sync_apk_signature.py` 从 CI 实际签名用的 keystore 读出证书指纹，写进 `phira-android/app/src/main/java/org/flos/phirapro/ApkSignatureVerifier.java`：

- `Build Android APK`（`main.yml`）和 `Android APK`（`android.yml`，由发布流程调用）在构建前同步一次。
- 构建完成后用 `apksigner verify --print-certs` 读出 APK 实际签名证书的指纹，确认与源码里的常量一致，不一致就构建失败。
- keystore 密码只经环境变量传给 `keytool`，不会出现在命令行或日志里。
- 两个工作流都要求四项 `PHIRA_PRO_*` 签名 Secret 齐全；缺任何一项直接失败，不再产出未签名 APK。

同步上游时不需要再手工处理这个文件。

iOS 产物未签名，安装前需自行签名，这条不受影响。

