# macOS 签名与验收

Browser 和 Electron 的标签发布共用 `macos-sign.yml`。两个架构分别在干净的 macOS
运行器上重签。原始构建产物名为 `unsigned-<tag>-<arch>`，不参与发布清单计算。
签名或公证任一失败都会阻止发布。普通手动构建保留临时签名，不接触密钥。

在 GitHub 仓库 Settings → Secrets and variables → Actions 中配置以下仓库密钥。

- `BUILD_CERTIFICATE_BASE64` 来自钥匙串导出的 Developer ID Application 证书及私钥。
  在 Mac 执行 `base64 -i "/path/to/DeveloperID.p12" | pbcopy` 后直接粘贴。
- `P12_PASSWORD` 使用该文件的非空导出密码。
- `APPLE_ID` 为开发者账号邮箱，`APPLE_TEAM_ID` 为证书所属的十位团队 ID。
- `APPLE_APP_SPECIFIC_PASSWORD` 使用该账号为公证生成的 App 专用密码。

仅在签名步骤导入临时钥匙串。保持发布标签和 main 的写入权限受控。
[GitHub 证书导入](https://docs.github.com/en/actions/how-tos/deploy/deploy-to-third-party-platforms/sign-xcode-applications)
及 [Apple 公证文档](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)
提供凭据准备和票据验证方法。

## 对已发布包单独签名

在 Actions 中选择 Sign and notarize macOS archives，选择 main，传入已发布的完整
标签名和独立核对过的原始 `SHASUMS256.txt` 文件本身的 SHA-256。任务不接受外部 URL。
脚本同时比对清单摘要、当前架构的原始归档摘要、包 ID、版本及架构。

签名按 Helper 到主程序的顺序执行，主程序保留 JIT 权限。Apple 返回 Accepted 后，
装订公证票据，重新打包并解压，验证签名、票据、Gatekeeper 及运行行为。
任务只有仓库读取权限，结果保存为 Actions 产物。更新公开下载前须独立核对
所有目标产物和原标签，重算清单并保留其他附件的原始摘要。

本地执行 `bash ci/macos/test-signing.sh` 可在无密钥环境测试拒绝路径和签名顺序。
