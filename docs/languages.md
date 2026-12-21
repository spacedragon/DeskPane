# Language

Open **Settings → Language** at the bottom of the sidebar, even with no paired devices. DeskPane saves the choice and applies it immediately to open and future app windows. If the change cannot be saved, the previous language stays in use. On Windows, a separately running service tray reads the preference when it next starts. The service can keep running. The tray, pairing review and setup use the preferences of the Windows account running each program.

**Follow system** is the default. DeskPane reads the preferred languages on macOS and Windows. On Linux it checks `LC_ALL`, `LC_MESSAGES`, `LANGUAGE` and `LANG` in order, including colon-separated lists. It uses the first supported language, with English as the fallback.

An explicit Chinese script takes precedence over region. Taiwan, Hong Kong and Macao use Traditional Chinese with Taiwan software terminology. Other Chinese regions use Simplified Chinese. You can also select **简体中文**, **繁體中文** or **English** directly. System permission dialogs follow the operating system. Terminal output comes from the remote shell.

## Glossary

| English | Simplified Chinese | Traditional Chinese |
| --- | --- | --- |
| Settings | 设置 | 設定 |
| Language | 语言 | 語言 |
| Follow system | 跟随系统 | 跟隨系統 |
| Device settings | 设备设置 | 裝置設定 |
| Host | 主机 | 主機 |
| Device | 设备 | 裝置 |
| Connected | 已连接 | 已連線 |
| Online | 在线 | 線上 |
| Not found | 未找到 | 找不到 |
| Unknown | 状态未知 | 狀態未知 |
| Pairing | 配对 | 配對 |
| Connection code | 连接码 | 連線碼 |
| Network video | 网络视频 | 網路視訊 |
| Capture card | 采集卡 | 擷取卡 |
| Open desktop | 进入桌面 | 開啟桌面 |
| View only | 仅观看 | 僅觀看 |
| Control | 键鼠控制 | 鍵盤與滑鼠控制 |
| Remote access | 本机被控 | 本機受控 |
| Terminal | 终端 | 終端機 |
| Clipboard sync | 剪贴板同步 | 剪貼簿同步 |
| Scene | 场景 | 情境 |
| Office / Game / Media | 办公 / 游戏 / 影音 | 辦公 / 遊戲 / 影音 |

## Adding a translation

Add one named entry to [the shared catalog](../host/crates/deskpane-i18n/src/messages.rs). Keep the English, Simplified Chinese and Traditional Chinese strings together. Use named format arguments. Rust checks every branch, even for languages other than the one you run. Run `python3 scripts/check-localization.py` to check the catalog and the macOS permission keys.

Use stable codes or structured fields between processes. Localize at the receiving UI. Preserve unfamiliar peer messages as supplied. Keep command-line output and diagnostic logs in English.
