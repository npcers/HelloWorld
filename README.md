# 小猪猪 APK 云端构建

手机上也能用：在 GitHub 里点 **Actions → 构建小猪猪 APK → Run workflow**，填表 → 跑完下载 artifact。

---

## 这是什么

对 `base/original.apk`（小浣熊 1.15 官方 debug 包）做**等长二进制 patch**，然后重签，产出一个：

- 应用名改为 **小猪猪**（桌面图标名 + 通知文案 + dex 内 UI 文案，共 14 处）
- 可选：**上游地址**换成你自己的站点
- 同步了 `SignatureGuard` 的证书指纹（否则网关不会启动）
- 重新计算了全部 dex 的 `adler32` + `SHA-1`
- 用**每次构建新生成的**密钥做 v2+v3 签名

**这不是编译，是重打包。** 原因见文末「为什么不是编译」。

## 为什么要同步证书指纹

原包的 `dev.raccoon2api.core.SignatureGuard` 里硬编码了一串期望值：

```kotlin
private val __verified = setOf("e69ccc662765790574abee560df4a537381f5591bb0a6625a832ac746e6ef596")
```

它是**原签名证书的 SHA-256**。`verify()` 会拿当前安装包的签名证书算 SHA-256 再比对。
一旦重签，这个值就对不上 → `GatewayManager.start()` 里 `return false` → **网关不启动**。

而这个值恰好是 **64 个十六进制字符**，所以每次构建时：
1. 生成新密钥
2. 算出新证书 SHA-256（也是 64 字符）
3. **等长原地替换**写进 `classes4.dex`

字节数不变 → dex 里所有偏移量都不用动。

## 怎么用

### 方式一：网页/手机点一下

1. 仓库 → **Actions** → 左侧选 **构建小猪猪 APK**
2. 右侧 **Run workflow**，填：
   - **应用名**：`小猪猪`（必须是 **3 个汉字**，因为原名「小浣熊」是 UTF-8 9 字节，等长替换的硬约束）
   - **新上游站点**：留空 = 不改；要改就填 `https://你的域名`
3. 跑完在本次运行的 **Artifacts** 里下载 `xiaozhuzhu-apk`

### 方式二：命令行

```bash
gh workflow run build.yml \
  -f app_name=小猪猪 \
  -f upstream_site=https://api.example.com
gh run watch
gh run download --name xiaozhuzhu-apk
```

## 上游地址的长度限制

原包里有三个字符串常量（都在 `classes6.dex`，`RaccoonProvider.<clinit>` 引用）：

| 原值 | 长度 |
|---|---|
| `https://xiaohuanxiong.com` | 25 |
| `https://xiaohuanxiong.com/api/web/auth/v1` | 41 |
| `https://xiaohuanxiong.com/api/web/llm/v2` | 40 |

**三者共用同一个主机名**，所以约束是 `8 + 主机名长度 + 路径长度 ≤ 原长度`

→ **主机名最长为 17 字符**（原 `xiaohuanxiong.com` 正好 17）。

超长时脚本会**明确报错并退出**，不会悄悄产出一个坏包：
```
❌ 新上游串太长："https://a-very-long-domain-name-here.com/api/web/auth/v1"(56B)
   > "https://xiaohuanxiong.com/api/web/auth/v1"(41B)。
   受原字符串长度限制，主机名最长 17 字符（原 xiaohuanxiong.com 正好 17）。
```

> 想突破 17 字符需要额外做「字符串重定位」（`classes6.dex` 里那块 446 字节的 `~~~{...}` 死区可以利用）。
> 现在没做，因为大多数域名都在 17 字符内。

### 只换域名够吗

**不够。** 新上游必须实现原来那一整套协议，否则改完只是从「连不上」变成「连上了全 404」：

```
GET  {mainSite}/code/authorize?login_source=desktop&appname=办公&state=…
回调  office-raccoon://auth/callback?code=…&state=…
POST {authBase}/login_with_authorization_code   {"authorization_code": "…"}
POST {authBase}/refresh                          {"refresh_token": "…"}
POST {llmBase}/chat/completions                  Bearer
GET  {llmBase}/model_catalog                     Bearer
GET  {mainSite}/api/web/points/v1/balance        Bearer
GET  {mainSite}/api/web/auth/v1/entitlement_info Bearer
POST {mainSite}/api/web/desktop/v1/login/points/grant   Bearer + X-Client-Platform: desktop-windows
GET  {mainSite}/api/web/office/v3/setting_info
GET  {mainSite}/api/web/points/v1/bills?paging.limit=20&paging.offset=0
```

## 安装：与旧版共存（已默认开启）

**Android 靠「包名」区分 App，不是靠签名。** 所以：

| 情况 | 结果 |
|---|---|
| 同包名 + 同签名 | 覆盖升级 ✅ |
| 同包名 + **不同签名** | **必须先卸载旧版** ❌ |
| **不同包名** | **两个共存** ✅（与签名无关） |

→ **重新签名解决不了共存问题，只有改包名才行。**

本流程默认把包名从 `dev.raccoon2api` 改成 **`dev.smallpigpig`**，所以：

```bash
adb install xiaozhuzhu.apk        # 直接装，不用卸载小浣熊
```

两个 App 各自独立，数据目录也独立：

```
小浣熊   → /data/data/dev.raccoon2api/
小猪猪   → /data/data/dev.smallpigpig/
```

**账号不会自动迁移**（数据目录不同）。如需把小浣熊的账号搬过去：

```bash
adb shell run-as dev.raccoon2api cat files/accounts.json > accounts.json
adb push accounts.json /data/local/tmp/
adb shell run-as dev.smallpigpig sh -c 'mkdir -p files && cp /data/local/tmp/accounts.json files/accounts.json'
```

### 包名的长度约束

改包名同样是**等长替换**，所以**新包名必须恰好 15 个字符**（原 `dev.raccoon2api` = 15）。
默认 `dev.smallpigpig` = 15 ✅。填别的长度会在构建时明确报错。

> `dev.xiaozhuzhu` 是 **14** 字符，不行。要补到 15，例如 `dev.xiaozhuzhu1`。

### 每次构建的签名都不同

workflow **每次运行都新生成密钥**，所以：
- 不同次构建出的 APK 签名不同 → 互相覆盖安装也会失败（但包名相同，仍是「同一个 App」）
- 想固定签名：把某次 `signing-keystore` artifact 里的 `ks.p12` 保存下来，
  用 `secrets` 注入（见 `build-from-source.yml` 的示例）

## 验证（装上后照着看）

| # | 检查 | 预期 |
|---|---|---|
| 1 | 桌面图标名 | `小猪猪` |
| 2 | 状态页有无「签名校验失败…」卡片 | **不应有**（有 = 证书同步没生效） |
| 3 | 启动网关 | 显示运行中，`http://127.0.0.1:<端口>` |
| 4 | **`http://127.0.0.1:<端口>/health`** | `{"ok":true,"service":"raccoon2api","provider":"raccoon","accounts":N,"models":M}` |
| 5 | `/v1/models` | `{"object":"list","data":[…],"meta":{"provider":"raccoon","source":"remote","count":N}}` |
| 6 | 悬浮窗文案 | `127.0.0.1:<端口> · 点击打开管理界面`（原包内写死 3065） |
| 7 | 加账号后 `files/accounts.json` | 恰好 10 个键，**无任何密码字段** |

第 4 条是最硬的验证：`/health` 的 JSON 字段名来自对 `Router.health()` 字节码的重建。

## 文件说明

```
base/original.apk                 ← 基底包（小浣熊 1.15，MD5 5a92695a…）
tools/build_patched_apk.py        ← patch + 重打包
tools/verify.py                   ← 构建后自检（CI 里失败会中断）
.github/workflows/build.yml       ← 主流程（手机可点）
.github/workflows/build-from-source.yml  ← 备用：将来拿到真·Gradle 工程后用
```

`build.yml` **不需要 Android SDK / Gradle**，只用 `python3 + openssl + apksigner + zipalign`，所以跑得快（1~2 分钟）。

## 为什么不是编译

`源码还原/` 目录里还原出的 Kotlin **不可能编译**：

| | 数量 |
|---|---|
| 已还原 | 8 个类 / 1126 行 |
| 原包实际 | **110 个类 / 914 个方法** |

还引用了 10 多个没还原的类（`LogSink`、`RaccoonModels`、`ModelInfo`、`HttpPlan`、
`HttpResponse`、`ParsedRequest`、`UpstreamError`…），并且缺全部资源、Gradle 脚本、manifest 源码。

**而且「编译复原源码」也验证不了复原的正确性** —— 那只是在测我自己写的代码。
真正的验证是：把复原得出的结论（证书指纹机制、`/health` 结构、账号字段）拿到**真实运行的 App** 上对照。
本仓库产出的 APK 正好能做这件事，验证清单见上。

要「新增上游」这种新功能，**必须拿到作者的 Gradle 工程**（它是 debug 包，作者手上必然有）。
那时把工程放进本仓库，用 `build-from-source.yml` 就能云构建。
