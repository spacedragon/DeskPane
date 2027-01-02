//! Each entry is English, Simplified Chinese, Traditional Chinese.
//! Explicit named arguments make missing or extra placeholders a compile error.
use super::{current, Language};
use std::fmt::{Debug, Display};

macro_rules! message {
    ($key:ident, $en:literal, $cn:literal, $tw:literal) => {
        pub fn $key() -> &'static str {
            current().$key()
        }

        impl Language {
            pub(super) fn $key(self) -> &'static str {
                match self {
                    Language::English => $en,
                    Language::Simplified => $cn,
                    Language::Traditional => $tw,
                }
            }
        }
    };
    ($key:ident($($arg:ident: $bound:ident),+), $en:literal, $cn:literal, $tw:literal) => {
        #[allow(clippy::too_many_arguments)]
        pub fn $key($($arg: impl $bound),+) -> String {
            match current() {
                Language::English => format!($en, $($arg = $arg),+),
                Language::Simplified => format!($cn, $($arg = $arg),+),
                Language::Traditional => format!($tw, $($arg = $arg),+),
            }
        }
    };
}

message!(audio_unsupported_platform,
    "Sound is not supported on this platform yet",
    "此平台暂不支持声音",
    "此平台尚不支援聲音");
message!(network_video,
    "Network video",
    "网络视频",
    "網路視訊");
message!(cannot_decode(codec: Debug),
    "This platform cannot decode {codec:?}",
    "此平台无法解码 {codec:?}",
    "此平台無法解碼 {codec:?}");
message!(network_audio_error(detail: Display),
    "Network audio: {detail}",
    "网络音频{detail}",
    "網路音訊{detail}");
message!(network_audio_detail(detail: Display),
    "Network audio {detail}",
    "网络音频 {detail}",
    "網路音訊 {detail}");
message!(audio_off,
    "Audio is off",
    "音频已关闭",
    "音訊已關閉");
message!(audio_paused_other_source,
    "Paused · No capture card",
    "已暂停（非采集卡源）",
    "已暫停（來源不是擷取卡）");
message!(audio_awaiting_permission,
    "Waiting for microphone permission…",
    "等待麦克风权限…",
    "正在等待麥克風權限…");
message!(audio_permission_denied,
    "Microphone permission is missing",
    "缺少麦克风权限",
    "缺少麥克風權限");
message!(audio_waiting_input(device: Display),
    "Waiting for input device ({device})",
    "等待输入设备 ({device})",
    "正在等待輸入裝置（{device}）");
message!(audio_waiting_output(device: Display),
    "Waiting for output device ({device})",
    "等待输出设备 ({device})",
    "正在等待輸出裝置（{device}）");
message!(audio_idle,
    "Audio is idle",
    "音频空闲",
    "音訊閒置");
message!(capture_card,
    "Capture card",
    "采集卡",
    "擷取卡");
message!(output,
    "Output",
    "输出",
    "輸出");
message!(monitor_tag,
    " [display]",
    " [显示器]",
    " [顯示器]");
message!(audio_muted_route(in_name: Display, out_name: Display, monitor_tag: Display),
    "Muted ({in_name} → {out_name}{monitor_tag})",
    "已静音 ({in_name} → {out_name}{monitor_tag})",
    "已靜音（{in_name} → {out_name}{monitor_tag}）");
message!(audio_hdmi_silent(in_name: Display, db: Display, out_name: Display, monitor_tag: Display),
    "{in_name} (HDMI silent {db} dB) → {out_name}{monitor_tag}",
    "{in_name} (HDMI 静音 {db} dB) → {out_name}{monitor_tag}",
    "{in_name}（HDMI 靜音 {db} dB）→ {out_name}{monitor_tag}");
message!(codec_waiting_output(codec: Display),
    "{codec} 48kHz · Waiting for output device",
    "{codec} 48kHz · 等待输出设备",
    "{codec} 48kHz · 正在等待輸出裝置");
message!(audio_fault(detail: Display),
    "Error ({detail})",
    "异常 ({detail})",
    "異常（{detail}）");
message!(codec_starting(codec: Display),
    "{codec} 48kHz · Starting…",
    "{codec} 48kHz · 启动中…",
    "{codec} 48kHz · 啟動中…");
message!(codec_muted(codec: Display),
    "{codec} 48kHz · Muted",
    "{codec} 48kHz · 已静音",
    "{codec} 48kHz · 已靜音");
message!(codec_ready(codec: Display),
    "{codec} 48kHz · Ready",
    "{codec} 48kHz · 已就绪",
    "{codec} 48kHz · 已就緒");
message!(hdmi_silence_warning,
    "The capture card input is silent (<-60 dBFS). Check that sound on the remote Windows computer goes to the HDMI capture card",
    "采集卡当前输入静音（<-60 dBFS），请检查远端 Windows 声音输出是否指向 HDMI 采集卡",
    "擷取卡目前的輸入為靜音（<-60 dBFS），請檢查遠端 Windows 的聲音輸出是否指向 HDMI 擷取卡");
message!(monitor_output_warning,
    "The output is a DP/HDMI display. If you hear nothing, switch to the MacBook Pro speakers or headphones",
    "当前输出为 DP/HDMI 显示器，若无声请切换到 MacBook Pro 扬声器或耳机",
    "目前的輸出為 DP/HDMI 顯示器，若沒有聲音請切換到 MacBook Pro 喇叭或耳機");
message!(playing,
    "Playing",
    "正在播放",
    "正在播放");
message!(waiting_output_device,
    "Waiting for output device",
    "等待输出设备",
    "正在等待輸出裝置");
message!(network_audio_48k,
    "Network audio 48kHz",
    "网络音频 48kHz",
    "網路音訊 48kHz");
message!(video_decoding_unavailable(error: Display),
    "Video decoding is unavailable: {error}",
    "视频解码不可用：{error}",
    "無法解碼視訊：{error}");
message!(terminals_in_use,
    "Terminal in use",
    "终端使用中",
    "終端機使用中");
message!(being_viewed,
    "Being viewed",
    "正在被观看",
    "正在被觀看");
message!(being_controlled,
    "Controlled",
    "被控中",
    "受控中");
message!(lan,
    "LAN",
    "局域网",
    "區域網路");
message!(route_direct,
    "Direct",
    "直连",
    "直接連線");
message!(video_no_card,
    "Video · No capture card",
    "视频 · 无采集卡",
    "視訊 · 沒有擷取卡");
message!(video_no_signal,
    "Video · No signal",
    "视频 · 无信号",
    "視訊 · 沒有訊號");
message!(video_signal(device_name: Display),
    "Video · Signal from {device_name}",
    "视频 · {device_name} 有信号",
    "視訊 · {device_name} 有訊號");
message!(video_fault,
    "Video · Error",
    "视频 · 异常",
    "視訊 · 異常");
message!(host_not_connected,
    "Host not connected",
    "主机未连接",
    "主機未連線");
message!(host_connecting,
    "Connecting to Host…",
    "主机连接中…",
    "主機連線中…");
message!(host_connected_by(route: Display),
    "Host · Connected ({route})",
    "主机 · {route} 已连接",
    "主機 · 已連線（{route}）");
message!(host_connect_failed,
    "Connection to Host failed",
    "主机连接失败",
    "主機連線失敗");
message!(pair_host_first,
    "Pair a Host first",
    "需先配对主机",
    "需要先配對主機");
message!(network_video_needs_repair,
    "This device uses the older TLS connection. Pair it again with automatic discovery or its short number to use network video",
    "当前设备为传统 TLS 连接，需通过自动发现或短号重新配对以启用网络视频",
    "目前的裝置使用傳統 TLS 連線，需要透過自動探索或短號重新配對才能使用網路視訊");
message!(network_video_not_enabled,
    "This Host does not have network video enabled",
    "当前主机未启用网络视频串流",
    "目前的主機未啟用網路視訊串流");
message!(auto_relay,
    "Automatic relay",
    "自动中继",
    "自動中繼");
message!(auto_relay_id(short_id: Display),
    "Automatic relay · {short_id}",
    "自动中继 · {short_id}",
    "自動中繼 · {short_id}");
message!(discovered_node,
    "Discovered device",
    "自动发现节点",
    "自動探索的裝置");
message!(lan_node(short_id: Display),
    "LAN device · {short_id}",
    "局域网节点 · {short_id}",
    "區域網路裝置 · {short_id}");
message!(auto_route,
    "Automatic route",
    "自动选路",
    "自動選擇路徑");
message!(terminal_unauthorized,
    "The pairing is invalid or was revoked. Pair this device again",
    "配对已失效或已被撤销，请重新配对此设备",
    "配對已失效或已被撤銷，請重新配對此裝置");
message!(terminal_not_permitted,
    "This Host still limits terminals. Allow them for this device on the Host, or update DeskPane there",
    "此主机仍限制终端使用。请在主机上允许此设备使用终端，或更新主机上的 DeskPane",
    "此主機仍限制使用終端機。請在主機上允許此裝置使用終端機，或更新主機上的 DeskPane");
message!(terminal_control_paused,
    "Remote access is turned off on the Host",
    "主机已关闭本机被控",
    "主機已關閉本機受控");
message!(terminal_expired,
    "The previous terminal has expired or was closed and cannot be resumed",
    "原终端已过期或已关闭，无法恢复",
    "原有的終端機已過期或已關閉，無法恢復");
message!(terminal_taken_over,
    "Another connection has taken over this terminal",
    "此终端已由另一个连接接管",
    "此終端機已由另一個連線接手");
message!(terminal_refused_or_failed(message: Display),
    "The Host refused or could not start the terminal: {message}",
    "主机拒绝或无法启动终端：{message}",
    "主機拒絕或無法啟動終端機：{message}");
message!(terminal_refused(message: Display),
    "The Host refused the terminal request: {message}",
    "主机拒绝了终端请求：{message}",
    "主機拒絕了終端機要求：{message}");
message!(local_host_not_running,
    "Remote access to this computer is not running",
    "本机被控功能没有运行",
    "本機受控功能沒有執行");
message!(isolated_no_service,
    "The system service cannot be managed with a separate profile",
    "隔离运行时不能管理系统服务",
    "使用獨立設定檔執行時無法管理系統服務");
message!(service_already_installed,
    "The system service is installed on this computer. Use it instead",
    "本机已安装系统服务，请使用该服务",
    "本機已安裝系統服務，請使用該服務");
message!(host_unsupported,
    "Remote access to this system is not supported yet",
    "此系统暂不支持被控",
    "此系統尚不支援受控");
message!(auto,
    "Auto",
    "自动",
    "自動");
message!(scene_game,
    "Game",
    "游戏",
    "遊戲");
message!(scene_media,
    "Media",
    "影音",
    "影音");
message!(scene_office,
    "Office",
    "办公",
    "辦公");
message!(sync_locked,
    "Active",
    "有效",
    "有效");
message!(sync_measuring,
    "Measuring",
    "校准中",
    "校準中");
message!(sync_no_audio,
    "No audio",
    "无音频",
    "沒有音訊");
message!(sync_no_video,
    "No picture",
    "无画面",
    "沒有畫面");
message!(sync_static,
    "Still picture",
    "静态画面",
    "靜態畫面");
message!(muted,
    "Muted",
    "已静音",
    "已靜音");
message!(sync_audio_stale,
    "Waiting for audio",
    "音频等待",
    "等待音訊");
message!(sync_switching,
    "Switching device",
    "设备切换",
    "切換裝置");
message!(sync_protected,
    "Protected desktop",
    "受保护桌面",
    "受保護的桌面");
message!(sync_hidden,
    "Window hidden",
    "窗口隐藏",
    "視窗已隱藏");
message!(not_connected,
    "Not connected",
    "未连接",
    "未連線");
message!(mode_auto(mode: Display),
    "Auto ({mode})",
    "自动（{mode}）",
    "自動（{mode}）");
message!(mode_manual_game,
    "Manual (Game)",
    "手动（游戏）",
    "手動（遊戲）");
message!(mode_manual_media,
    "Manual (Media)",
    "手动（影音）",
    "手動（影音）");
message!(host_identity_changed,
    "The Host identity does not match the saved pairing. Pair again",
    "主机身份与配对记录不符，请重新配对",
    "主機身分與配對記錄不符，請重新配對");
message!(hello_send_failed(e: Display),
    "Could not send the connection request: {e}",
    "发送 Hello 失败: {e}",
    "傳送連線要求失敗：{e}");
message!(host_refused(message: Display),
    "The Host refused the connection: {message}",
    "主机拒绝连接：{message}",
    "主機拒絕連線：{message}");
message!(handshake_unexpected(other: Display),
    "Unexpected reply while connecting: {other}",
    "握手响应异常: {other}",
    "連線時收到異常回應：{other}");
message!(host_closed_handshake,
    "The Host closed the connection while connecting",
    "主机在握手期间关闭了连接",
    "主機在建立連線期間關閉了連線");
message!(handshake_read_failed(e: Display),
    "Could not read the Host response: {e}",
    "读取握手响应失败: {e}",
    "讀取主機的回應失敗：{e}");
message!(welcome_timeout,
    "The Host did not answer in time",
    "等待主机响应超时",
    "等待主機回應逾時");
message!(send_failed(e: Display),
    "Sending failed: {e}",
    "发送失败: {e}",
    "傳送失敗：{e}");
message!(heartbeat_timeout,
    "The Host stopped responding. The connection was closed",
    "主机心跳超时，连接已断开",
    "主機沒有回應，連線已中斷");
message!(host_error(message: Display),
    "Host error: {message}",
    "主机错误：{message}",
    "主機錯誤：{message}");
message!(host_closed_connection,
    "The Host closed the connection",
    "主机已关闭连接",
    "主機已關閉連線");
message!(connection_lost(e: Display),
    "Connection lost: {e}",
    "连接中断: {e}",
    "連線中斷：{e}");
message!(reselect_lan_device,
    "Choose the LAN device again",
    "请重新选择局域网设备",
    "請重新選擇區域網路裝置");
message!(lan_unverifiable,
    "Could not verify the LAN connection",
    "无法核对局域网连接",
    "無法核對區域網路連線");
message!(lan_identity_changed,
    "The Host identity does not match. Search again",
    "主机身份不符，请重新发现",
    "主機身分不符，請重新探索");
message!(lan_direct_lost,
    "The direct LAN connection was lost. Search for the device again",
    "局域网直连已中断，请重新发现设备",
    "區域網路直接連線已中斷，請重新探索裝置");
message!(rediscover_device,
    "Search for the device again",
    "请重新发现设备",
    "請重新探索裝置");
message!(lan_address_mismatch,
    "The direct LAN address does not match. Search for the device again",
    "局域网直连地址不符，请重新发现设备",
    "區域網路直接連線位址不符，請重新探索裝置");
message!(pairing_cancelled_here,
    "Pairing was cancelled",
    "已取消配对",
    "已取消配對");
message!(lan_path_lost,
    "The direct LAN connection was interrupted. Start pairing again once the network is stable",
    "局域网直连已中断，请在网络稳定后重新发起配对",
    "區域網路直接連線已中斷，請在網路穩定後重新發起配對");
message!(pair_confirm_timeout,
    "The Host did not confirm the pairing in time",
    "等待主机确认配对超时",
    "等待主機確認配對逾時");
message!(lan_pair_closed_early,
    "The LAN pairing connection closed before a decision arrived. Check the Host and the direct network, then search again",
    "局域网配对连接提前关闭，未收到审批结果，请检查主机服务和直连网络后重新发现",
    "區域網路配對連線提前關閉，未收到審核結果，請檢查主機服務和網路後重新探索");
message!(pair_reply_unexpected,
    "Unexpected pairing reply. Check the Host version",
    "收到异常配对响应，请检查主机版本",
    "收到異常的配對回應，請檢查主機版本");
message!(display_number(number: Display),
    "Display {number}",
    "显示器 {number}",
    "顯示器 {number}");
message!(display_number_name(number: Display, clean_name: Display),
    "Display {number} ({clean_name})",
    "显示器 {number} ({clean_name})",
    "顯示器 {number}（{clean_name}）");
message!(ticket_missing,
    "The address of the Host is missing",
    "缺少主机的连接地址",
    "缺少主機的連線位址");
message!(reselect_discovered,
    "Choose the discovered device again",
    "请重新选择已发现的设备",
    "請重新選擇已探索到的裝置");
message!(lan_only,
    "This works only on the same LAN. Check the network, or use the short number or a manual IP",
    "仅支持同一局域网直连，请检查网络，或改用短号或手动 IP",
    "僅支援同一區域網路內的直接連線，請檢查網路，或改用短號或手動 IP");
message!(host_device_identity_changed,
    "The device identity of the Host does not match the saved pairing",
    "主机的设备身份与配对记录不符",
    "主機的裝置身分與配對記錄不符");
message!(direct_pairing_unavailable,
    "The other device does not support direct pairing or cannot be reached. Update the Host, or use the short number or a manual IP",
    "对方不支持直接配对或暂不可达，请更新主机，或改用短号或手动 IP",
    "對方不支援直接配對或暫時無法連線，請更新主機，或改用短號或手動 IP");
message!(lan_direct_unverifiable,
    "Could not verify a direct LAN connection. Use the short number or a manual IP",
    "无法验证局域网直连，请改用短号或手动 IP",
    "無法驗證區域網路直接連線，請改用短號或手動 IP");
message!(host_identity_unverified,
    "Could not verify the device identity of the Host",
    "主机的设备身份验证失败",
    "主機的裝置身分驗證失敗");
message!(local_key_read_failed(e: Display),
    "Could not read the security key of this device: {e}",
    "读取本机安全密钥失败: {e}",
    "讀取本機安全金鑰失敗：{e}");
message!(remote_host,
    "remote Host",
    "远程主机",
    "遠端主機");
message!(route_direct_v4,
    "Direct IPv4",
    "直连 IPv4",
    "直接連線 IPv4");
message!(route_direct_v6,
    "Direct IPv6",
    "直连 IPv6",
    "直接連線 IPv6");
message!(route_relay,
    "Relay",
    "中继",
    "中繼");
message!(route_other,
    "Other",
    "其他",
    "其他");
message!(unknown,
    "Unknown",
    "未知",
    "未知");
message!(connect_timeout(timeout_secs: Display, endpoint: Display),
    "No answer from {endpoint} after {timeout_secs} s. Check that the Host is running and the network works",
    "连接超时（{timeout_secs}s）：无法连接到 {endpoint}，请检查主机是否运行及网络连通性",
    "連線逾時（{timeout_secs} 秒）：無法連線到 {endpoint}，請檢查主機是否正在執行以及網路是否正常");
message!(tcp_connect_failed(endpoint: Display, source: Display),
    "TCP connection failed ({endpoint}): {source}",
    "TCP 连接失败 ({endpoint}): {source}",
    "TCP 連線失敗（{endpoint}）：{source}");
message!(fingerprint_mismatch(expected: Display, actual: Display),
    "The TLS certificate fingerprint does not match: expected {expected}, got {actual}",
    "TLS 证书指纹不匹配：期望 {expected}，实际 {actual}",
    "TLS 憑證指紋不符：預期 {expected}，實際 {actual}");
message!(tls_handshake_failed(detail: Display),
    "TLS handshake failed: {detail}",
    "TLS 握手失败: {detail}",
    "TLS 交握失敗：{detail}");
message!(quic_connect_failed(detail: Display),
    "QUIC connection failed: {detail}",
    "QUIC 连接失败: {detail}",
    "QUIC 連線失敗：{detail}");
message!(configuration_error(detail: Display),
    "Configuration error: {detail}",
    "配置错误: {detail}",
    "設定錯誤：{detail}");
message!(terminal_identity_changed,
    "The Host identity does not match the saved pairing. The terminal connection was refused",
    "主机身份与配对记录不符，已拒绝终端连接",
    "主機身分與配對記錄不符，已拒絕終端機連線");
message!(terminal_reply_timeout,
    "The Host did not answer the terminal request in time",
    "等待主机响应终端请求超时",
    "等待主機回應終端機要求逾時");
message!(terminal_heartbeat_timeout,
    "The terminal connection stopped responding",
    "终端心跳超时",
    "終端機連線沒有回應");
message!(terminal_request_failed(error: Display),
    "Could not send the terminal request: {error}",
    "发送终端请求失败: {error}",
    "傳送終端機要求失敗：{error}");
message!(terminal_needs_upgrade,
    "This Host version does not support independent terminals. Update the Host",
    "此主机版本不支持独立终端，请升级主机",
    "此主機版本不支援獨立終端機，請更新主機");
message!(terminal_closed_handshake,
    "The Host closed the connection while connecting",
    "主机在握手期间关闭了连接",
    "主機在建立連線期間關閉了連線");
message!(terminal_read_failed(error: Display),
    "Could not read the Host response: {error}",
    "读取主机响应失败：{error}",
    "讀取主機回應失敗：{error}");
message!(terminal_closed_by_host,
    "The Host closed the terminal connection",
    "主机已关闭终端连接",
    "主機已關閉終端機連線");
message!(terminal_connection_lost(error: Display),
    "Terminal connection lost: {error}",
    "终端连接中断: {error}",
    "終端機連線中斷：{error}");
message!(terminal_send_failed(error: Display),
    "The terminal could not send: {error}",
    "终端发送失败: {error}",
    "終端機傳送失敗：{error}");
message!(system_keys_note_mac,
    "While controlling, physical keys bypass the Chinese input method. The Mac keeps ⌃⌥, ⌃⌘F, ⌥⌘T and ⇧⌘M",
    "远控激活时绕过中文 IME 直传物理 CGKeyCode，本机保留 ⌃⌥/⌃⌘F/⌥⌘T/⇧⌘M",
    "遠端控制時略過中文輸入法直接傳送實體按鍵，本機保留 ⌃⌥/⌃⌘F/⌥⌘T/⇧⌘M");
message!(system_keys_note,
    "While controlling, physical keys bypass the Chinese input method. Press Ctrl+Alt to release before using local shortcuts",
    "远控激活时绕过中文 IME 直传物理按键。先按 Ctrl+Alt 释放，再使用本机快捷键",
    "遠端控制時略過中文輸入法直接傳送實體按鍵。請先按 Ctrl+Alt 釋放，再使用本機快速鍵");
message!(terminal_keys_mac,
    "Ctrl+C interrupt · ⌘C copy · ⌘V paste · ⌘T new tab · ⌘W close",
    "Ctrl+C 中断 · ⌘C 复制 · ⌘V 粘贴 · ⌘T 新标签 · ⌘W 关闭",
    "Ctrl+C 中斷 · ⌘C 複製 · ⌘V 貼上 · ⌘T 新分頁 · ⌘W 關閉");
message!(terminal_keys,
    "Ctrl+C interrupt · Ctrl+Shift+C copy · Ctrl+Shift+V paste · Ctrl+Shift+T new tab · Ctrl+Shift+W close",
    "Ctrl+C 中断 · Ctrl+Shift+C 复制 · Ctrl+Shift+V 粘贴 · Ctrl+Shift+T 新标签 · Ctrl+Shift+W 关闭",
    "Ctrl+C 中斷 · Ctrl+Shift+C 複製 · Ctrl+Shift+V 貼上 · Ctrl+Shift+T 新分頁 · Ctrl+Shift+W 關閉");
message!(this_computer,
    "This computer",
    "本机",
    "本機");
message!(no_shared_desktop_reconnect,
    "The Host is not sharing a desktop. Turn on sharing on the Host, then connect again",
    "主机未共享桌面。请在主机上开启共享后重新连接",
    "主機未分享桌面。請在主機上開啟分享後重新連線");
message!(no_shared_desktop_pair,
    "The Host is not sharing a desktop. Pair again with its short number and a code, and turn on sharing on the Host",
    "主机未共享桌面。请用主机的短号和码重新配对，并在主机上开启共享",
    "主機未分享桌面。請用主機的短號和碼重新配對，並在主機上開啟分享");
message!(net_audio_starting_main,
    "Network audio 48 kHz · Starting…",
    "网络音频 48 kHz · 正在启动…",
    "網路音訊 48 kHz · 正在啟動…");
message!(net_audio_on_open,
    "Network audio 48 kHz · Starts with the desktop",
    "网络音频 48 kHz · 进入桌面自动启用",
    "網路音訊 48 kHz · 開啟桌面時自動啟用");
message!(audio_starting_main,
    "48 kHz · Starting…",
    "48 kHz · 正在启动…",
    "48 kHz · 正在啟動…");
message!(audio_on_open,
    "48 kHz · Starts with the desktop",
    "48 kHz · 进入桌面自动启用",
    "48 kHz · 開啟桌面時自動啟用");
message!(net_audio_starting,
    "Network audio 48 kHz · Starting…",
    "网络音频 48 kHz · 启动中…",
    "網路音訊 48 kHz · 啟動中…");
message!(net_audio_on_connect,
    "Network audio 48 kHz · Starts when connected",
    "网络音频 48 kHz · 连接后启用",
    "網路音訊 48 kHz · 連線後啟用");
message!(audio_starting,
    "48 kHz · Starting…",
    "48 kHz · 启动中…",
    "48 kHz · 啟動中…");
message!(audio_on_connect,
    "48 kHz · Starts when connected",
    "48 kHz · 连接后启用",
    "48 kHz · 連線後啟用");
message!(network_video_armed,
    "Network video is selected. The stream starts when you open the desktop",
    "已选网络视频，进入桌面后开始串流",
    "已選擇網路視訊，開啟桌面後開始串流");
message!(no_shared_display,
    "No shared display",
    "未共享显示器",
    "未分享顯示器");
message!(default_display,
    "Default display",
    "默认显示器",
    "預設顯示器");
message!(display_id(id: Display),
    "Display ({id})",
    "显示器 ({id})",
    "顯示器（{id}）");
message!(network_video_from(name: Display),
    "Network video · {name}",
    "网络视频 · {name}",
    "網路視訊 · {name}");
message!(waiting_for_display,
    "Waiting for Windows to confirm the displayed frame…",
    "正在等待 Windows 确认画面已显示…",
    "正在等待 Windows 確認畫面已顯示…");
message!(picture_stalled,
    "The picture has stopped. Recovering…",
    "画面暂时停滞，正在恢复…",
    "畫面暫時停住，正在恢復…");
message!(input_released(keys: Display),
    "Keyboard and mouse released with {keys}. Click the picture to take control again",
    "已通过 {keys} 释放键鼠控制，点击画面可重新进入控制",
    "已透過 {keys} 釋放鍵盤與滑鼠，按一下畫面可重新控制");
message!(connecting_to_host(address: Display),
    "Connecting to Host {address}…",
    "正在连接主机 {address}…",
    "正在連線到主機 {address}…");
message!(no_shared_desktop_terminal,
    "The Host is not sharing a desktop. You can open a terminal if the Host allows it",
    "主机未共享桌面。可单独打开终端，需主机授权",
    "主機未分享桌面。可單獨開啟終端機，需要主機授權");
message!(connected_to(name: Display, path_label: Display),
    "Connected to {name} ({path_label})",
    "已连接到 {name} ({path_label})",
    "已連線到 {name}（{path_label}）");
message!(connected_no_network_video,
    "Connected, but this Host does not have network video enabled",
    "已连接主机，但主机未启用网络视频串流",
    "已連線到主機，但主機未啟用網路視訊串流");
message!(remote_paused_input(reason: Display),
    "The remote side paused keyboard and mouse control ({reason})",
    "远端暂停了键鼠控制 ({reason})",
    "遠端暫停了鍵盤與滑鼠控制（{reason}）");
message!(displays_changed_input_paused,
    "The displays on the Host changed. Click the picture if keyboard and mouse do not resume.",
    "主机的屏幕发生变化。如果键鼠没有自动恢复，请点击画面。",
    "主機的螢幕發生變化。如果鍵盤與滑鼠沒有自動恢復，請點擊畫面。");
message!(update_host_for_control,
    "Update the Host before using control with network video",
    "请更新主机端后再使用网络画面控制",
    "請先更新主機，再使用網路畫面控制");
message!(video_mode_unsupported,
    "The Host does not support this video mode",
    "主机不支持当前视频流模式",
    "主機不支援目前的視訊串流模式");
message!(office_chroma_444,
    "Office High-Clarity (4:4:4)",
    "办公高清模式（4:4:4）",
    "辦公高畫質模式（4:4:4）");
message!(office_chroma_444_hint,
    "Sharp text and UI colors in Office mode via HEVC 4:4:4. Games and unsupported devices stay 4:2:0.",
    "在办公模式下使用 HEVC 4:4:4 呈现更锐利的文字与色彩；游戏和不支持的设备保持 4:2:0。",
    "在辦公模式下使用 HEVC 4:4:4 呈現更銳利的文字與色彩；遊戲與不支援的裝置維持 4:2:0。");
message!(chroma_next_connection,
    "Applies in Office mode on next connection (4:2:0 in games)",
    "下次连接在办公模式生效（游戏保持 4:2:0）",
    "下次連線於辦公模式生效（遊戲維持 4:2:0）");
message!(chroma_off_status,
    "Off · 4:2:0",
    "关闭 · 4:2:0",
    "關閉 · 4:2:0");
message!(chroma_active_444,
    "Active · HEVC 4:4:4",
    "已生效 · HEVC 4:4:4",
    "已生效 · HEVC 4:4:4");
message!(chroma_active_420,
    "Active · 4:2:0",
    "当前 · 4:2:0",
    "目前 · 4:2:0");
message!(chroma_fallback_status(reason: Display),
    "4:2:0 · {reason}",
    "4:2:0 · {reason}",
    "4:2:0 · {reason}");
message!(chroma_waiting_stream,
    "Enabled · waiting for network stream",
    "已开启 · 等待网络视频流",
    "已開啟 · 正在等待網路視訊串流");
message!(chroma_reason_game_mode,
    "Game mode uses 4:2:0 for frame rate",
    "游戏模式使用 4:2:0 以保持帧率",
    "遊戲模式使用 4:2:0 以維持影格率");
message!(chroma_reason_encoder_unsupported,
    "Host encoder does not support HEVC 4:4:4",
    "远端编码器不支持 HEVC 4:4:4",
    "遠端編碼器不支援 HEVC 4:4:4");
message!(chroma_reason_converter_unsupported,
    "Host GPU cannot convert 4:4:4 frames",
    "远端显卡不支持 4:4:4 转换",
    "遠端顯示卡不支援 4:4:4 轉換");
message!(chroma_reason_init_failed,
    "Host 4:4:4 encoder failed to start",
    "远端 4:4:4 编码器启动失败",
    "遠端 4:4:4 編碼器啟動失敗");
message!(chroma_reason_client_unsupported,
    "This device cannot hardware-decode HEVC 4:4:4",
    "当前设备不支持 HEVC 4:4:4 硬件解码",
    "目前裝置不支援 HEVC 4:4:4 硬體解碼");
message!(chroma_reason_host_unsupported,
    "Host version or GPU lacks HEVC 4:4:4",
    "远端版本或显卡不支持 HEVC 4:4:4",
    "遠端版本或顯示卡不支援 HEVC 4:4:4");
message!(chroma_reason_decode_fallback,
    "Decoder fell back to 4:2:0",
    "解码器已回退到 4:2:0",
    "解碼器已退回至 4:2:0");
message!(chroma_reason_fallback_generic,
    "Running in 4:2:0",
    "当前以 4:2:0 运行",
    "目前以 4:2:0 運作");
message!(encoder_wrong_vendor,
    "The selected encoder does not match this graphics adapter",
    "所选编码器与当前显卡不匹配",
    "所選編碼器與目前顯示卡不相符");
message!(encoder_disabled_by_preference,
    "This encoder was skipped by manual encoder settings",
    "手动编码器设置已跳过此编码器",
    "手動編碼器設定已略過此編碼器");
message!(encoder_in_cooldown,
    "This encoder is temporarily paused after a recent failure",
    "此编码器因近期故障已暂时冷却",
    "此編碼器因近期故障已暫時冷卻");
message!(encoder_not_implemented,
    "This native encoder backend is not implemented yet",
    "此原生编码器后端尚未实现",
    "此原生編碼器後端尚未實作");
message!(encoder_runtime_missing,
    "The graphics encoder runtime could not be loaded",
    "无法加载显卡编码器运行时",
    "無法載入顯示卡編碼器執行環境");
message!(encoder_api_unsupported,
    "The graphics driver encoder API version is too old",
    "显卡驱动的编码器 API 版本过旧",
    "顯示卡驅動程式的編碼器 API 版本過舊");
message!(encoder_codec_unsupported,
    "This encoder does not support the requested video codec",
    "此编码器不支持所请求的视频编码格式",
    "此編碼器不支援所請求的視訊編碼格式");
message!(encoder_format_unsupported,
    "This encoder does not support the requested pixel format",
    "此编码器不支持所请求的像素格式",
    "此編碼器不支援所請求的像素格式");
message!(encoder_resolution_unsupported,
    "This encoder does not support the requested resolution",
    "此编码器不支持所请求的分辨率",
    "此編碼器不支援所請求的解析度");
message!(encoder_fps_unsupported,
    "This encoder does not support the requested frame rate",
    "此编码器不支持所请求的帧率",
    "此編碼器不支援所請求的影格率");
message!(encoder_session_limit,
    "The hardware encoder session limit was reached",
    "已达到硬件编码器会话数量上限",
    "已達到硬體編碼器工作階段數量上限");
message!(encoder_param_invalid,
    "The encoder rejected an invalid parameter",
    "编码器拒绝了无效参数",
    "編碼器拒絕了無效參數");
message!(encoder_param_unsupported,
    "The encoder does not support a required setting",
    "编码器不支持所需的参数设置",
    "編碼器不支援所需的參數設定");
message!(encoder_device_lost,
    "The graphics device was reset or removed while encoding",
    "编码期间显卡设备被重置或移除",
    "編碼期間顯示卡裝置被重設或移除");
message!(encoder_timeout,
    "The encoder timed out waiting for output",
    "编码器等待输出超时",
    "編碼器等待輸出逾時");
message!(encoder_output_mismatch,
    "The encoder returned an unexpected frame",
    "编码器返回了不匹配的帧",
    "編碼器傳回了不相符的影格");
message!(encoder_qp_restore_failed,
    "The encoder failed to restore quality settings and was restarted",
    "编码器未能恢复画质设置，已触发重启",
    "編碼器未能恢復畫質設定，已觸發重新啟動");
message!(encoder_config_invalid,
    "The encoder configuration or manual override is invalid",
    "编码器配置或手动覆盖选项无效",
    "編碼器設定或手動覆寫選項無效");
message!(encoder_backend_failed,
    "The encoder backend reported a failure",
    "编码器后端报告故障",
    "編碼器後端回報故障");

message!(video_encoder_fault,
    "The network video encoder failed",
    "网络视频编码器异常",
    "網路視訊編碼器異常");
message!(stereo,
    "stereo",
    "双声道",
    "立體聲");
message!(mono,
    "mono",
    "单声道",
    "單聲道");
message!(network_audio_unsupported,
    "The Host does not support network audio",
    "主机不支持网络音频流",
    "主機不支援網路音訊串流");
message!(network_audio_fault,
    "The remote side could not capture audio",
    "远端网络音频采集异常",
    "遠端網路音訊擷取異常");
message!(connect_failed_to(host_name: Display, reason: Display),
    "Could not connect to {host_name}: {reason}",
    "连接 {host_name} 失败：{reason}",
    "連線到 {host_name} 失敗：{reason}");
message!(compare_tag(tag: Display),
    "Verification code  {tag}  ·  Compare it in the Host window, or under “Review request” in the tray. Allow only if they match",
    "核对标识  {tag}  ·  请在主机弹窗或托盘「查看申请」核对，标识一致再允许",
    "核對碼  {tag}  ·  請在主機視窗或系統匣的「檢視要求」中核對，一致時再允許");
message!(route_pending,
    "The direct connection is not ready and the request was not sent. Search for the device again later",
    "直连路径尚未就绪，申请未送审，请稍后重新发现设备",
    "直接連線尚未就緒，要求未送審，請稍後重新探索裝置");
message!(route_invalid,
    "Could not verify a direct LAN connection. The request was not sent. Use the short number or a manual IP",
    "无法验证局域网直连，申请未送审，请改用短号或手动 IP",
    "無法驗證區域網路直接連線，要求未送審，請改用短號或手動 IP");
message!(route_changed,
    "The direct LAN connection changed during pairing. Start pairing again once the network is stable",
    "配对期间局域网直连发生变化，请在网络稳定后重新发起配对",
    "配對期間區域網路直接連線發生變化，請在網路穩定後重新發起配對");
message!(request_invalid,
    "The Host did not receive a valid pairing request. Check the network and try again",
    "主机未收到有效的配对申请，请检查网络后重新申请",
    "主機未收到有效的配對要求，請檢查網路後重試");
message!(pairing_rejected,
    "The other side declined the pairing request. Contact them first",
    "对方拒绝了配对申请，请先联系对方",
    "對方拒絕了配對要求，請先聯絡對方");
message!(approval_timeout,
    "Nobody approved the request in time. Try again and check it within 30 seconds in the Host window, or under “Review request” in the tray",
    "等待批准超时，请重新申请并在 30 秒内通过主机弹窗或托盘「查看申请」核对",
    "等待核准逾時，請重新提出要求，並在 30 秒內透過主機視窗或系統匣的「檢視要求」核對");
message!(request_cancelled,
    "The request was cancelled. Start pairing again",
    "申请已取消，请重新发起配对",
    "要求已取消，請重新配對");
message!(pairing_busy,
    "The Host is busy, already trusts this device, or received too many requests. Check its device list and try again later",
    "主机忙、已信任此设备或申请过于频繁，请先检查设备列表，稍后再试",
    "主機忙碌中、已信任此裝置或要求過於頻繁，請先檢查裝置清單，稍後再試");
message!(pairing_device_limit,
    "32 devices paired. Revoke one on the Host and retry.",
    "已配对 32 台，请先在主机上撤销一台再重试。",
    "已配對 32 部，請先在主機上撤銷一部再重試。");
message!(pairing_save_failed,
    "The Host could not save the pairing. Check the Host and try again",
    "主机未能保存配对，请检查主机状态后重试",
    "主機未能儲存配對，請檢查主機狀態後重試");
message!(pairing_incomplete,
    "Pairing did not finish. Check the message on the Host",
    "配对未完成，请核对主机的提示",
    "配對未完成，請查看主機的提示");
message!(no_auth_token,
    "The Host returned no authorization token",
    "主机未返回授权令牌",
    "主機未傳回授權權杖");
message!(pairing_request_stale,
    "The pairing request is no longer valid",
    "配对请求已失效",
    "配對要求已失效");
message!(paired_open_desktop(name: Display),
    "Paired with {name}. Click “Open desktop” to connect",
    "已成功配对 {name}，点击「进入桌面」即可自动连接",
    "已成功配對 {name}，按一下「開啟桌面」即可自動連線");
message!(paired_new_device(name: Display),
    "Paired with {name} (connects when you open the desktop)",
    "已配对新设备 {name}（进入桌面时自动连接）",
    "已配對新裝置 {name}（開啟桌面時自動連線）");
message!(pairing_store_failed(e: Display),
    "Could not save the pairing: {e}",
    "保存配对信息失败: {e}",
    "儲存配對資訊失敗：{e}");
message!(left_desktop,
    "Closed the desktop and disconnected from the Host",
    "已退出桌面并断开与主机的连接",
    "已結束桌面並中斷與主機的連線");
message!(pair_before_terminal,
    "Pair a Host before opening a terminal",
    "请先配对一台主机，再打开独立终端",
    "請先配對一台主機，再開啟獨立終端機");
message!(terminal_window_title(name: Display),
    "DeskPane Terminal · {name}",
    "DeskPane 终端 · {name}",
    "DeskPane 終端機 · {name}");
message!(unpaired_device,
    "The device was unpaired",
    "已取消配对该设备",
    "已取消配對該裝置");
message!(network_video_chosen,
    "Network video is selected. The stream and network audio start when you open the desktop",
    "已选择网络视频，进入桌面后自动开始串流与网络音频",
    "已選擇網路視訊，開啟桌面後自動開始串流與網路音訊");
message!(host_input_disabled,
    "This Host does not allow keyboard and mouse control",
    "当前主机未开放键鼠控制",
    "目前的主機未開放鍵盤與滑鼠控制");
message!(pair_before_control,
    "No Host is paired yet. Pair one in the main window before turning on control",
    "尚未配对主机，请先在主窗口配对后再开启键鼠控制",
    "尚未配對主機，請先在主視窗配對，再開啟鍵盤與滑鼠控制");
message!(sent_ctrl_alt_del,
    "Sent Ctrl + Alt + Del",
    "已发送 Ctrl + Alt + Del",
    "已傳送 Ctrl + Alt + Del");
message!(input_control,
    "Control",
    "键鼠控制",
    "鍵盤與滑鼠控制");
message!(view_only,
    "View only",
    "仅观看",
    "僅觀看");
message!(leave_session_first,
    "End the current session before opening another device",
    "请先退出当前会话，再进入另一台设备",
    "請先結束目前的工作階段，再開啟另一台裝置");
message!(pair_or_view,
    "Pair a Host first, or click “View only” to preview the capture card",
    "请先配对一台主机，或点击「仅观看」预览采集卡画面",
    "請先配對一台主機，或按一下「僅觀看」預覽擷取卡畫面");
message!(session_window_title,
    "DeskPane Remote Session",
    "DeskPane 远程会话",
    "DeskPane 遠端工作階段");
message!(card_missing(name: Display),
    "“{name}” was not found. It resumes when you plug it in again",
    "未检测到「{name}」，重新接入后自动恢复",
    "未偵測到「{name}」，重新接上後自動恢復");
message!(waiting_video_signal,
    "Waiting for video signal…",
    "等待视频信号…",
    "正在等待視訊訊號…");
message!(tip_controlled(name: Display),
    "DeskPane · Controlled by {name}",
    "DeskPane · 本机被控中 {name}",
    "DeskPane · {name} 正在控制本機");
message!(tip_viewed(name: Display),
    "DeskPane · {name} is viewing this computer",
    "DeskPane · {name} 正在观看本机",
    "DeskPane · {name} 正在觀看本機");
message!(tip_terminals,
    "DeskPane · Remote terminal in use",
    "DeskPane · 远程终端使用中",
    "DeskPane · 遠端終端機使用中");
message!(tip_idle,
    "DeskPane · Idle",
    "DeskPane · 空闲",
    "DeskPane · 閒置");
message!(tip_waiting,
    "DeskPane · Waiting for connections",
    "DeskPane · 等待连接",
    "DeskPane · 等待連線");
message!(tip_paused,
    "DeskPane · Remote access is off",
    "DeskPane · 本机被控已关闭",
    "DeskPane · 本機受控已關閉");
message!(unsupported_here,
    "Not supported on this system",
    "此系统暂不支持",
    "此系統尚不支援");
message!(service_stopped,
    "Service stopped",
    "服务已停止",
    "服務已停止");
message!(remote_access_starting,
    "Starting…",
    "正在启动…",
    "正在啟動…");
message!(turned_off,
    "Off",
    "已关闭",
    "已關閉");
message!(connecting_dots,
    "Connecting…",
    "正在连接…",
    "正在連線…");
message!(service_running,
    "Service running",
    "服务运行中",
    "服務執行中");
message!(running_with_app,
    "Running with the app",
    "随应用运行中",
    "隨應用程式執行中");
message!(unsupported_detail,
    "This system cannot share its screen or accept input yet. You can only control other devices.",
    "此系统还没有画面采集和输入支持，只能控制其他设备。",
    "此系統尚不支援畫面擷取和輸入，只能控制其他裝置。");
message!(service_detail,
    "Starts with Windows · An administrator creates codes or approves nearby requests",
    "开机自启 · 由管理员取码或批准附近请求",
    "開機自動啟動 · 由管理員取碼或核准附近要求");
message!(foreground_detail,
    "Runs with your user rights · Cannot operate administrator windows, the lock screen or the sign-in screen · Stops when you quit",
    "以当前用户权限运行 · 不能操作管理员窗口、锁屏和登录界面 · 退出应用即停止",
    "以目前使用者權限執行 · 無法操作系統管理員視窗、鎖定畫面和登入畫面 · 結束應用程式即停止");
message!(remote_access,
    "Remote access",
    "本机被控",
    "本機受控");
message!(turn_on_remote_access,
    "Turn on remote access",
    "开启本机被控",
    "開啟本機受控");
message!(pause_question,
    "Turn off remote access?",
    "关闭本机被控？",
    "關閉本機受控？");
message!(pause_detail,
    "All control, viewing and terminals end at once, and nobody can connect until you turn it on again.",
    "所有正在进行的控制、观看和终端会立即断开。重新开启前，其他设备无法连接。",
    "所有進行中的控制、觀看和終端機會立即中斷。重新開啟前，其他裝置無法連線。");
message!(disconnect_and_pause,
    "Turn off",
    "关闭",
    "關閉");
message!(wants_to_pair(name: Display),
    "“{name}” wants to pair with this computer",
    "「{name}」请求与本机配对",
    "「{name}」要求與本機配對");
message!(compare_code(code: Display),
    "Verification code {code}. Make sure the other side shows the same",
    "核对码 {code}，请确认与对方显示的一致",
    "核對碼 {code}，請確認與對方顯示的一致");
message!(device_key(key: Display),
    "Device key {key}",
    "设备密钥 {key}",
    "裝置金鑰 {key}");
message!(cancels_in(seconds: Display),
    "Cancels in {seconds} s",
    "{seconds} 秒后自动取消",
    "{seconds} 秒後自動取消");
message!(deny,
    "Decline",
    "拒绝",
    "拒絕");
message!(review_and_approve,
    "Review and approve",
    "查看并批准",
    "檢視並核准");
message!(allow_pairing,
    "Allow pairing",
    "允许配对",
    "允許配對");
message!(generate_again,
    "New code",
    "重新生成",
    "重新產生");
message!(pair_new_device,
    "Pair a new device",
    "配对新设备",
    "配對新裝置");
message!(expires_in(minutes: Display, seconds: Display),
    "Expires in {minutes}:{seconds:02}",
    "{minutes}:{seconds:02} 后失效",
    "{minutes}:{seconds:02} 後失效");
message!(service_code_warning,
    "Once paired, this device can control the entire computer, including the lock screen and administrator windows.",
    "配对后，对方可控制整台电脑，包括锁屏和管理员窗口。",
    "配對後，對方可控制整台電腦，包括鎖定畫面和系統管理員視窗。");
message!(code_unavailable,
    "Cannot create a code. Check remote access and try again in a minute.",
    "无法生成配对码。请检查本机被控开关，一分钟后重试。",
    "無法產生配對碼。請檢查本機被控開關，一分鐘後重試。");
message!(cancel_code,
    "Invalidate code",
    "作废配对码",
    "作廢配對碼");
message!(desktop_cleaning,
    "Wait for the previous desktop session to finish closing before creating a pairing code.",
    "请等上一个桌面会话关闭后再生成配对码。",
    "請等上一個桌面工作階段關閉後再產生配對碼。");
message!(pair_guest_active,
    "A guest is using the desktop. Disconnect the guest before creating a pairing code.",
    "访客正在使用桌面，请先断开访客再生成配对码。",
    "訪客正在使用桌面，請先中斷訪客連線再產生配對碼。");
message!(desktop_cleanup_stalled,
    "Desktop cleanup did not finish. Restart the Host.",
    "桌面清理未完成，请重启主机程序。",
    "桌面清理未完成，請重新啟動主機程式。");
message!(pairing_is_trust,
    "Once paired, a device can view and control this computer, including its files and terminal.",
    "配对后，对方可以查看和控制这台电脑，包括文件和终端。",
    "配對後，對方可以查看和控制這台電腦，包括檔案和終端機。");
message!(pairing_covers_everything,
    "Nothing to allow here any more. A paired device can already use the gamepad, terminals and files. To end its access, unpair it.",
    "这里不再需要授权。已配对的设备可以直接使用手柄、终端和文件；要停止访问，请撤销配对。",
    "這裡不再需要授權。已配對的裝置可以直接使用手把、終端機和檔案；要停止存取，請撤銷配對。");
message!(service_withholds,
    "The installed service is an earlier version that still limits some paired devices. Update it to give paired devices full access.",
    "已安装的服务是旧版本，仍限制了部分已配对设备。更新服务后，已配对的设备即可使用全部功能。",
    "已安裝的服務是舊版本，仍限制了部分已配對裝置。更新服務後，已配對的裝置即可使用全部功能。");
message!(copy_ticket,
    "Copy connection address",
    "复制连接地址",
    "複製連線位址");
message!(lan_address,
    "LAN address",
    "局域网地址",
    "區域網路位址");
message!(paired_devices,
    "Paired devices",
    "已配对设备",
    "已配對裝置");
message!(no_paired_devices,
    "No paired devices yet",
    "还没有配对的设备",
    "尚無已配對的裝置");
message!(gamepad_driver_title,
    "Virtual gamepad driver",
    "虚拟手柄驱动",
    "虛擬手把驅動程式");
message!(gamepad_install,
    "Install gamepad driver",
    "安装手柄驱动",
    "安裝手把驅動程式");
message!(gamepad_missing,
    "Install ViGEmBus on this PC to use a remote gamepad.",
    "在这台电脑上安装 ViGEmBus 后，即可使用远程手柄。",
    "在這台電腦上安裝 ViGEmBus 後，即可使用遠端手把。");
message!(gamepad_install_hint,
    "DeskPane downloads and verifies ViGEmBus 1.22.0, a discontinued third-party driver. Approve the Windows prompt and finish setup.",
    "DeskPane 将下载并验证已停止维护的第三方驱动 ViGEmBus 1.22.0。请确认 Windows 管理员提示并完成安装。",
    "DeskPane 將下載並驗證已停止維護的第三方驅動程式 ViGEmBus 1.22.0。請確認 Windows 系統管理員提示並完成安裝。");
message!(gamepad_installing,
    "Setting up ViGEmBus… Follow any prompts from Windows and the installer.",
    "正在安装 ViGEmBus… 请按 Windows 和安装程序的提示操作。",
    "正在安裝 ViGEmBus… 請依照 Windows 與安裝程式的提示操作。");
message!(gamepad_installed,
    "ViGEmBus is installed. Paired devices can use their gamepad here.",
    "已安装 ViGEmBus，已配对的设备可以直接使用手柄。",
    "已安裝 ViGEmBus，已配對的裝置可以直接使用手把。");
message!(gamepad_restart,
    "Restart Windows to finish installing ViGEmBus.",
    "请重启 Windows 以完成 ViGEmBus 安装。",
    "請重新啟動 Windows 以完成 ViGEmBus 安裝。");
message!(gamepad_cancelled,
    "Installation cancelled.",
    "已取消安装。",
    "已取消安裝。");
message!(gamepad_failed,
    "Could not install ViGEmBus. Check your network and administrator permissions, then try again.",
    "未能安装 ViGEmBus。请检查网络和管理员权限后重试。",
    "無法安裝 ViGEmBus。請檢查網路和系統管理員權限後再試一次。");
message!(gamepad_unknown,
    "Unable to check whether ViGEmBus is installed.",
    "无法确认是否已安装 ViGEmBus。",
    "無法確認是否已安裝 ViGEmBus。");
message!(revoke_pairing,
    "Unpair",
    "撤销配对",
    "撤銷配對");
message!(revoke_question(name: Display, id: Display),
    "Unpair “{name}” ({id})?",
    "撤销「{name}」（{id}）的配对？",
    "撤銷「{name}」（{id}）的配對？");
message!(revoke_detail,
    "Its session and terminals end at once. It must pair again to reconnect.",
    "它的会话和终端会立即断开，再次连接需要重新配对。",
    "它的工作階段和終端機會立即中斷，再次連線需要重新配對。");
message!(update_service,
    "Update service",
    "更新服务",
    "更新服務");
message!(update_service_question,
    "Update the system service with this program?",
    "用本程序更新系统服务？",
    "用本程式更新系統服務？");
message!(update_service_detail,
    "The installed service differs from this program. Updating keeps pairings and settings. Remote control stops briefly, and older trays and apps that run from the installation folder are closed. A stopped service stays stopped.",
    "已安装的服务程序与本程序不同。更新会保留配对和设置，远控会短暂断开，从安装目录运行的旧版托盘和应用会被关闭。已停止的服务更新后仍保持停止。",
    "已安裝的服務程式與本程式不同。更新會保留配對和設定，遠端控制會短暫中斷，從安裝目錄執行的舊版系統匣程式和應用程式會被關閉。已停止的服務更新後仍保持停止。");
message!(stop_service,
    "Stop service",
    "停止服务",
    "停止服務");
message!(stop_service_question,
    "Stop the system service?",
    "停止系统服务？",
    "停止系統服務？");
message!(stop_service_detail,
    "All remote control ends. The service starts again with Windows.",
    "所有远控会断开。下次开机时服务会自动启动。",
    "所有遠端控制會中斷。下次開機時服務會自動啟動。");
message!(start_service,
    "Start service",
    "启动服务",
    "啟動服務");
message!(uninstall_service,
    "Uninstall service",
    "卸载服务",
    "解除安裝服務");
message!(uninstall_service_question,
    "Uninstall the system service?",
    "卸载系统服务？",
    "解除安裝系統服務？");
message!(uninstall_service_detail,
    "This deletes the service certificate of this computer and the pairings of all visiting devices. Devices you saved for outgoing connections stay.",
    "会删除本机的服务证书和所有来访设备的配对。已保存的外连设备不受影响。",
    "會刪除本機的服務憑證和所有來訪裝置的配對。已儲存的外連裝置不受影響。");
message!(install_service,
    "Install as system service",
    "安装为系统服务",
    "安裝為系統服務");
message!(how_it_runs,
    "How it runs",
    "运行方式",
    "執行方式");
message!(run_mode_service,
    "A separate system service provides remote access. Closing this app does not affect it.",
    "由独立的系统服务提供。关闭本应用不影响服务。",
    "由獨立的系統服務提供。關閉本應用程式不影響服務。");
message!(run_mode_app,
    "A system service can start with Windows and also covers the lock screen and administrator windows. Installing and starting it needs an administrator. This app always runs with normal rights.",
    "系统服务可以开机自启，并支持锁屏和管理员窗口。安装和启动需要管理员确认，本应用始终以普通权限运行。",
    "系統服務可以開機自動啟動，並支援鎖定畫面和系統管理員視窗。安裝和啟動需要系統管理員確認，本應用程式始終以一般權限執行。");
message!(paired_device,
    "Paired device",
    "已配对设备",
    "已配對裝置");
message!(now_viewed,
    "This computer is being viewed",
    "本机正在被观看",
    "本機正在被觀看");
message!(now_controlled,
    "This computer is being controlled",
    "本机被控中",
    "本機受控中");
message!(visitor_connected(name: Display, host: Display),
    "“{name}” is connected to {host}",
    "「{name}」已连接到 {host}",
    "「{name}」已連線到 {host}");
message!(disconnect_now,
    "Disconnect now",
    "立即断开",
    "立即中斷");
message!(current_session,
    "Current session",
    "当前会话",
    "目前工作階段");
message!(device,
    "Device",
    "设备",
    "裝置");
message!(permission,
    "Permission",
    "权限",
    "權限");
message!(view_and_control,
    "View the screen, control keyboard and mouse",
    "查看画面并控制键鼠",
    "查看畫面並控制鍵盤與滑鼠");
message!(clipboard,
    "Clipboard",
    "剪贴板",
    "剪貼簿");
message!(not_allowed,
    "Not allowed",
    "已禁止",
    "已禁止");
message!(syncing_text,
    "Syncing text",
    "正在同步文本",
    "正在同步文字");
message!(not_used,
    "Not used",
    "未使用",
    "未使用");
message!(terminal,
    "Terminal",
    "终端",
    "終端機");
message!(running_count(count: Display),
    "{count} running",
    "{count} 个正在运行",
    "{count} 個執行中");
message!(input_limited,
    "Input limited",
    "输入受限",
    "輸入受限");
message!(back_to_client_hint,
    "Going back does not disconnect the other side or affect devices you control from here.",
    "返回客户端不会断开对方，也不影响本机正在控制的其他设备。",
    "返回用戶端不會中斷對方連線，也不影響本機正在控制的其他裝置。");
message!(disconnect_and_pause_control,
    "Disconnect and turn off remote access",
    "断开并关闭本机被控",
    "中斷並關閉本機受控");
message!(back_to_client,
    "Back to my devices",
    "返回客户端",
    "返回用戶端");
message!(pairing_banner(name: Display),
    "“{name}” wants to pair with this computer. Open “Remote access” to answer",
    "「{name}」请求与本机配对，请到「本机被控」处理",
    "「{name}」要求與本機配對，請到「本機受控」處理");
message!(controlled_banner(name: Display, time: Display),
    "Under remote control · {name} · {time}",
    "本机被控中 · {name} · {time}",
    "本機受控中 · {name} · {time}");
message!(viewed_banner(name: Display, time: Display),
    "{name} is viewing this computer · {time}",
    "{name} 正在观看本机 · {time}",
    "{name} 正在觀看本機 · {time}");
message!(terminals_banner(count: Display),
    "Remote terminals running on this computer: {count}",
    "有 {count} 个远程终端正在本机运行",
    "有 {count} 個遠端終端機正在本機執行");
message!(show,
    "Show",
    "查看",
    "檢視");
message!(disconnect,
    "Disconnect",
    "断开",
    "中斷");
message!(cancel,
    "Cancel",
    "取消",
    "取消");
message!(view_only_hint,
    "View without sending keyboard or mouse input",
    "观看画面，不转发键鼠输入",
    "觀看畫面，不轉送鍵盤與滑鼠輸入");
message!(terminal_hint,
    "Open a tabbed terminal on this device",
    "打开此设备的独立多标签终端",
    "開啟此裝置的獨立多分頁終端機");
message!(file_transfer,
    "File transfer",
    "文件传输",
    "檔案傳輸");
message!(coming_soon,
    "Coming soon",
    "即将推出",
    "即將推出");
message!(device_settings,
    "Device settings",
    "设备设置",
    "裝置設定");
message!(power,
    "Power",
    "电源",
    "電源");
message!(power_hint,
    "Shut down, sleep, or wake this computer",
    "关机、睡眠或唤醒这台电脑",
    "關機、睡眠或喚醒這台電腦");
message!(power_shutdown,
    "Shut down",
    "关机",
    "關機");
message!(power_sleep,
    "Sleep",
    "睡眠",
    "睡眠");
message!(power_on,
    "Power on",
    "开机",
    "開機");
message!(power_confirm_title(action: Display, name: Display),
    "{action} “{name}”?",
    "对“{name}”{action}？",
    "對「{name}」{action}？");
message!(power_confirm_shutdown,
    "The computer will shut down. Unsaved work will be lost, and you will need to turn it on again to use it.",
    "这台电脑将关机。未保存的内容会丢失，之后需要重新开机才能使用。",
    "這台電腦將關機。未儲存的內容會遺失，之後需要重新開機才能使用。");
message!(power_confirm_sleep,
    "The computer will go to sleep. To use it again, wake it with Power on from the same local network, or wake it at the computer itself.",
    "这台电脑将进入睡眠。之后要使用时，请在同一局域网内点「开机」，或在电脑旁唤醒。",
    "這台電腦將進入睡眠。之後要使用時，請在同一區域網路內點「開機」，或在電腦旁喚醒。");
message!(power_confirm_wake,
    "Send a wake signal to this computer over the local network. This only works on the same local network and is not guaranteed to succeed.",
    "向这台电脑发送局域网唤醒信号。仅在同一局域网内有效，且不保证成功。",
    "向這台電腦發送區域網路喚醒訊號。僅在同一區域網路內有效，且不保證成功。");
message!(power_cancel,
    "Cancel",
    "取消",
    "取消");
message!(power_confirm_action,
    "Confirm",
    "确认",
    "確認");
message!(power_sent(action: Display, name: Display),
    "Sent: {action} “{name}”",
    "已发送：对“{name}”{action}",
    "已傳送：對「{name}」{action}");
message!(power_automation_prompt,
    "This computer is asking for permission. Approve the prompt on that computer, or enable DeskPane under System Settings > Privacy & Security > Automation, then try again.",
    "这台电脑正在询问授权。请在那台电脑上批准提示，或在「系统设置 > 隐私与安全性 > 自动化」中启用 DeskPane，然后重试。",
    "這台電腦正在詢問授權。請在那台電腦上批准提示，或在「系統設定 > 隱私權與安全性 > 自動化」中啟用 DeskPane，然後重試。");
message!(power_denied,
    "This computer does not allow this device to control its power.",
    "这台电脑不允许此设备控制电源。",
    "這台電腦不允許此裝置控制電源。");
message!(power_unsupported,
    "This computer cannot be turned off or put to sleep from here.",
    "这台电脑不支持从这里关机或睡眠。",
    "這台電腦不支援從這裡關機或睡眠。");
message!(power_failed,
    "The computer did not respond. Try again later.",
    "这台电脑没有回应，请稍后再试。",
    "這台電腦沒有回應，請稍後再試。");
message!(power_refused,
    "The computer could not do that.",
    "这台电脑无法完成这个操作。",
    "這台電腦無法完成這個操作。");
message!(power_wake_sent(name: Display),
    "Wake signal sent to “{name}”.",
    "已向“{name}”发送唤醒信号。",
    "已向「{name}」傳送喚醒訊號。");
message!(power_wake_failed(name: Display),
    "Could not send a wake signal to “{name}”.",
    "无法向“{name}”发送唤醒信号。",
    "無法向「{name}」傳送喚醒訊號。");
message!(power_no_wake_info,
    "Wake information is not recorded yet. Connect once, then you can wake this computer from here.",
    "尚未记录唤醒信息。先连接一次，之后就可以从这里唤醒这台电脑。",
    "尚未記錄喚醒資訊。先連線一次，之後就可以從這裡喚醒這台電腦。");
message!(power_unknown,
    "Connect once to see whether this computer can be shut down or put to sleep from here.",
    "先连接一次，查看这台电脑能否从这里关机或睡眠。",
    "先連線一次，查看這台電腦能否從這裡關機或睡眠。");
message!(power_sleeping(name: Display),
    "“{name}” is going to sleep.",
    "“{name}”正在进入睡眠。",
    "「{name}」正在進入睡眠。");
message!(power_shutting_down(name: Display),
    "“{name}” is shutting down.",
    "“{name}”正在关机。",
    "「{name}」正在關機。");
message!(settings_hint,
    "Video source, display, audio, clipboard and control",
    "视频源、显示器、音频、剪贴板和远程控制",
    "視訊來源、顯示器、音訊、剪貼簿和遠端控制");
message!(missing_switch(missing: Display),
    "{missing}. You can switch to network video",
    "{missing}，也可切换到网络视频",
    "{missing}，也可切換到網路視訊");
message!(video_unavailable(reason: Display),
    "Network video unavailable · {reason}",
    "网络视频不可用 · {reason}",
    "無法使用網路視訊 · {reason}");
message!(remembered_card(name: Display),
    "The desktop opens with network video and audio · Saved external input “{name}”",
    "进入桌面时使用网络音视频 · 已记住外部输入「{name}」",
    "開啟桌面時使用網路影音 · 已記住外部輸入「{name}」");
message!(auto_av,
    "Connect video and audio when opening the desktop",
    "进入桌面时自动连接视频和音频",
    "開啟桌面時自動連線視訊和音訊");
message!(search_devices,
    "Search devices",
    "搜索设备",
    "搜尋裝置");
message!(address_hint,
    "e.g. 192.168.1.20 or 100.64.0.20",
    "例如 192.168.1.20 或 100.64.0.20",
    "例如 192.168.1.20 或 100.64.0.20");
message!(control_started(name: Display),
    "“{name}” started controlling this computer",
    "「{name}」开始控制本机",
    "「{name}」開始控制本機");
message!(invalid_ticket,
    "Invalid Host address. Pair again",
    "无法识别主机的连接地址，请重新配对",
    "無法辨識主機的連線位址，請重新配對");
message!(invalid_address,
    "Enter a valid Host address and port",
    "请填写有效的主机地址与端口",
    "請填寫有效的主機位址與連線埠");
message!(my_devices,
    "My devices",
    "我的设备",
    "我的裝置");
message!(no_devices,
    "Click + to pair a device",
    "暂无已配对设备，点击 + 配对",
    "目前沒有配對的裝置，按一下 + 配對");
message!(standby_video_hint,
    "Open the desktop to start video",
    "进入桌面后开始显示画面",
    "開啟桌面後開始顯示畫面");
message!(never_opened_hint,
    "Not opened yet. The picture appears after you open the desktop",
    "还没有打开过，进入桌面后这里会显示画面",
    "尚未開啟過，開啟桌面後這裡會顯示畫面");
message!(no_last_picture_hint,
    "No saved picture. An up-to-date Host leaves one after the next session",
    "没有保存的画面，主机为最新版本时会在下次离开桌面后保留",
    "沒有儲存的畫面，主機為最新版本時會在下次離開桌面後保留");
message!(live_picture,
    "Live",
    "实时画面",
    "即時畫面");
message!(last_session_image(time: Display),
    "Last session · {time}",
    "上次画面 · {time}",
    "上次畫面 · {time}");
message!(no_preview_hint,
    "No preview yet. An up-to-date Windows Host sends one while it is online",
    "暂无预览，最新版本的 Windows 主机在线时会自动发送",
    "尚無預覽，最新版本的 Windows 主機在線時會自動傳送");
message!(preview_at(time: Display),
    "Preview · {time}",
    "预览 · {time}",
    "預覽 · {time}");
message!(keep_last_picture,
    "Show blurred desktop previews",
    "显示模糊处理的桌面预览",
    "顯示模糊處理的桌面預覽");
message!(keep_last_picture_hint,
    "The Host sends one blurred still when it comes online. It is never saved. Turning this off hides it immediately.",
    "主机上线时发送一张模糊处理的静态预览，不会保存到磁盘。关闭后立即隐藏。",
    "主機上線時傳送一張模糊處理的靜態預覽，不會儲存到磁碟。關閉後立即隱藏。");
message!(preview_opt_out_pending,
    "Previews are off for now. DeskPane couldn’t save this setting and will retry. Keep the app open until it saves.",
    "预览已暂时关闭。设置保存失败，DeskPane 会自动重试。请保持应用运行，直到保存成功。",
    "預覽已暫時關閉。設定儲存失敗，DeskPane 會自動重試。請保持應用程式執行，直到儲存成功。");
message!(preferences_recovered,
    "The settings file was damaged. A backup was saved and defaults were restored.",
    "设置文件损坏，已备份并恢复默认",
    "設定檔損毀，已備份並還原為預設值");
message!(session_window_failed,
    "Couldn’t open the session window. Try again.",
    "无法打开会话窗口，请重试",
    "無法開啟工作階段視窗，請再試一次");
message!(preferences_save_failed,
    "Couldn’t save the setting",
    "无法保存设置",
    "無法儲存設定");
message!(privacy,
    "Privacy",
    "隐私",
    "隱私");
message!(connect,
    "Connect",
    "连接",
    "連線");
message!(by_address,
    "Connect by address",
    "通过地址连接",
    "透過位址連線");
message!(no_source,
    "No video source selected",
    "未选择视频源",
    "未選擇視訊來源");
message!(audio_on_link,
    "48 kHz · Starts on connection",
    "连接后启用 · 48 kHz",
    "連線後啟用 · 48 kHz");
message!(on_open,
    "Starts with the desktop",
    "进入桌面后启用",
    "開啟桌面後啟用");
message!(unpaired,
    "Unpaired",
    "未配对",
    "未配對");
message!(online,
    "Online",
    "在线",
    "線上");
message!(not_found,
    "Not found",
    "未找到",
    "找不到");
message!(unknown_state,
    "Unknown",
    "状态未知",
    "狀態未知");
message!(checking_state,
    "Checking",
    "检查中",
    "檢查中");
message!(online_detail,
    "This device answers right now. You are not connected to it.",
    "设备现在可以连接，目前没有连接。",
    "裝置目前可以連線，尚未連線。");
message!(not_found_detail,
    "No answer on the known addresses. The device may be off, asleep, on another network or blocked by a firewall.",
    "已知地址没有回应。设备可能已关机、休眠、在其他网络，或被防火墙拦截。",
    "已知位址沒有回應。裝置可能已關機、休眠、在其他網路，或被防火牆阻擋。");
message!(unknown_state_detail,
    "This device cannot be checked right now. This computer has no network or cannot reach the relay.",
    "现在无法检查这台设备，本机没有网络或连不上中继。",
    "目前無法檢查這台裝置，本機沒有網路或連不上中繼。");
message!(nearby_devices,
    "Nearby, not paired",
    "附近未配对的设备",
    "附近未配對的裝置");
message!(pair_nearby(name: Display),
    "Pair with {name}",
    "配对 {name}",
    "配對 {name}");
message!(pair_short,
    "Pair",
    "配对",
    "配對");
message!(unnamed_device,
    "Unnamed device",
    "未命名设备",
    "未命名裝置");
message!(connecting,
    "Connecting",
    "连接中",
    "連線中");
message!(connection_failed,
    "Connection failed",
    "连接失败",
    "連線失敗");
message!(local_preview,
    "Local preview",
    "本地预览",
    "本機預覽");
message!(exit_other(source: Display),
    "{source} · Close the other session first",
    "{source} · 请先退出另一台设备的会话",
    "{source} · 請先結束另一台裝置的工作階段");
message!(checking_desktop,
    "Checking desktop sharing…",
    "正在确认主机是否共享桌面…",
    "正在確認主機是否分享桌面…");
message!(terminal_only,
    "No shared desktop · Terminal requires Host permission",
    "主机未共享桌面 · 可单独打开终端，需主机授权",
    "主機未分享桌面 · 可單獨開啟終端機，需主機授權");
message!(pair_for_desktop,
    "Pair to use the desktop or terminal. Capture card preview works without pairing",
    "进入桌面或使用终端前需配对设备，采集卡可直接观看",
    "開啟桌面或使用終端機前需配對裝置，擷取卡可直接觀看");
message!(check_online,
    "Connection failed. Check that the Host is online and try again",
    "连接失败，请确认主机在线后重试",
    "連線失敗，請確認主機在線上後重試");
message!(waiting_signal(source: Display),
    "{source} · Waiting for video",
    "{source} · 等待视频信号",
    "{source} · 等待視訊訊號");
message!(device_actions,
    "Device actions",
    "设备操作",
    "裝置操作");
message!(cancel_connection,
    "Cancel connection",
    "取消连接",
    "取消連線");
message!(return_session,
    "Resume session",
    "返回会话",
    "返回工作階段");
message!(notifications,
    "Notifications",
    "通知",
    "通知");
message!(count_notifications(notices_count: Display),
    "Notifications ({notices_count})",
    "通知 ({notices_count})",
    "通知 ({notices_count})");
message!(open_desktop,
    "Open desktop",
    "进入桌面",
    "開啟桌面");
message!(preview_card,
    "Pair a Host or click “View only” to preview the capture card",
    "请先配对主机，或点击「仅观看」预览采集卡画面",
    "請先配對主機，或按一下「僅觀看」預覽擷取卡畫面");
message!(network_audio,
    "Network audio",
    "网络音频",
    "網路音訊");
message!(passthrough,
    "Audio passthrough",
    "音频直通",
    "音訊直通");
message!(latency_suffix(ms: Display),
    " · {ms} ms latency",
    " · 延迟 {ms} ms",
    " · 延遲 {ms} ms");
message!(connected_suffix,
    " · Connected",
    " · 已连接",
    " · 已連線");
message!(connecting_suffix,
    " · Connecting…",
    " · 连接中…",
    " · 連線中…");
message!(failed_suffix,
    " · Failed",
    " · 连接失败",
    " · 連線失敗");
message!(unpaired_label,
    "Unpaired device",
    "未配对设备",
    "未配對裝置");
message!(protocol_v1,
    "v1 · QUIC or TLS / TCP",
    "v1 · QUIC 或 TLS / TCP",
    "v1 · QUIC 或 TLS / TCP");
message!(connection_info,
    "Connection details",
    "连接信息",
    "連線資訊");
message!(address,
    "Address",
    "地址",
    "位址");
message!(identity,
    "Host identity",
    "主机身份",
    "主機身分");
message!(protocol,
    "Protocol",
    "协议",
    "通訊協定");
message!(last_failure(err_msg: Display),
    "Last connection failed: {err_msg}",
    "上次连接失败：{err_msg}",
    "上次連線失敗：{err_msg}");
message!(recent_sessions,
    "Recent sessions",
    "最近会话",
    "最近工作階段");
message!(local_history,
    "Local history",
    "本机记录",
    "本機記錄");
message!(empty_history,
    "Click “Open desktop” to start your first session",
    "暂无会话记录，点击“进入桌面”开始远程会话",
    "目前沒有工作階段記錄，按一下「開啟桌面」開始遠端工作階段");
message!(next_use,
    "Applies next time you use this device",
    "下次使用这台设备时生效",
    "下次使用這台裝置時生效");
message!(capture_title(name: Display),
    "{name} · Capture and audio",
    "{name} · 采集与音频详情",
    "{name} · 擷取與音訊詳情");
message!(back_settings,
    "Back to settings",
    "返回设备设置",
    "返回裝置設定");
message!(refresh_devices,
    "Refresh devices",
    "刷新设备",
    "重新整理裝置");
message!(video_source,
    "Video source",
    "视频源",
    "視訊來源");
message!(waiting_frame,
    "Waiting for first frame",
    "等待首帧",
    "等待第一個影格");
message!(audio,
    "Audio",
    "音频",
    "音訊");
message!(audio_delay(audio_summary: Display, lat_ms: Display),
    "{audio_summary} · {lat_ms:.1} ms latency",
    "{audio_summary} · 延迟 {lat_ms:.1} ms",
    "{audio_summary} · 延遲 {lat_ms:.1} ms");
message!(input_peak(in_db: Display),
    "Input peak: {in_db:.1} dBFS",
    "输入峰值: {in_db:.1} dBFS",
    "輸入峰值： {in_db:.1} dBFS");
message!(output_peak(out_db: Display),
    "Output peak: {out_db:.1} dBFS",
    "输出峰值: {out_db:.1} dBFS",
    "輸出峰值： {out_db:.1} dBFS");
message!(card_input,
    "Capture card audio input",
    "采集卡音频输入",
    "擷取卡音訊輸入");
message!(follow_card,
    "Follow capture card",
    "自动跟随采集卡",
    "自動跟隨擷取卡");
message!(off,
    "Off",
    "关闭",
    "關閉");
message!(audio_output,
    "Audio output",
    "音频输出",
    "音訊輸出");
message!(system_default,
    "System default",
    "系统默认",
    "系統預設");
message!(mic_required,
    "Allow microphone access in System Settings to capture USB audio, then try again.",
    "缺少麦克风权限，无法采集 USB 音频。请在系统设置授权后点击重试。",
    "缺少麥克風權限，無法擷取 USB 音訊。請在系統設定授權後按一下重試。");
message!(retry_permission,
    "Try again",
    "重试权限",
    "重新要求權限");
message!(unmute,
    "Unmute",
    "取消静音",
    "取消靜音");
message!(mute,
    "Mute",
    "静音",
    "靜音");
message!(volume_value(value: Display),
    "Volume {value}%",
    "音量 {value}%",
    "音量 {value}%");
message!(volume,
    "Volume",
    "音量",
    "音量");
message!(mute_unfocused,
    "Mute when window loses focus",
    "窗口失焦静音",
    "視窗失焦靜音");
message!(settings_title(name: Display),
    "{name} · Device settings",
    "{name} · 设备设置",
    "{name} · 裝置設定");
message!(back_home,
    "Home",
    "返回主页",
    "返回首頁");
message!(display_clipboard,
    "Display and clipboard",
    "显示与剪贴板",
    "顯示與剪貼簿");
message!(saved_device,
    "Saved for this device only. Current session unchanged",
    "仅保存到此设备，不影响当前会话",
    "僅儲存到此裝置，不影響目前工作階段");
message!(pair_for_display,
    "Pair to choose a display and sync the clipboard for each device",
    "配对后可为每台设备选择显示器并设置剪贴板同步",
    "配對後可為每台裝置選擇顯示器並設定剪貼簿同步");
message!(display,
    "Display",
    "显示器",
    "顯示器");
message!(sync_clipboard,
    "Clipboard sync",
    "剪贴板同步",
    "剪貼簿同步");
message!(clipboard_sync_not_enabled,
    "Clipboard sync is still off because the connection is busy. Try again in a moment.",
    "连接繁忙，剪贴板同步仍处于关闭状态。请稍后重试。",
    "連線忙碌，剪貼簿同步仍處於關閉狀態。請稍後再試。");
message!(clipboard_off_unsaved,
    "Clipboard sync is off, but the choice wasn’t saved. It may turn on again after you restart DeskPane.",
    "剪贴板同步已关闭，但此设置未能保存。重新启动 DeskPane 后可能会再次开启。",
    "剪貼簿同步已關閉，但此設定未能儲存。重新啟動 DeskPane 後可能會再次開啟。");
message!(clipboard_on_unsaved,
    "The clipboard setting wasn’t saved. Sync will be off the next time you connect.",
    "剪贴板设置未能保存。下次连接时，剪贴板同步仍会关闭。",
    "剪貼簿設定未能儲存。下次連線時，剪貼簿同步仍會關閉。");
message!(clipboard_off_on_host,
    "Clipboard sync is off on the Host",
    "主机上的剪贴板同步已关闭",
    "主機上的剪貼簿同步已關閉");
message!(use_gamepad,
    "Use my gamepad",
    "使用本机手柄",
    "使用本機手把");
message!(use_gamepad_hint,
    "A gamepad connected here also works on the other computer while you control it",
    "控制对方电脑时，接在本机上的手柄也能使用",
    "控制對方電腦時，接在本機上的手把也能使用");
message!(vsync,
    "Vertical sync (VSync)",
    "垂直同步（VSync）",
    "垂直同步（VSync）");
message!(vsync_hint,
    "On: video follows the display refresh rate. Off: new frames are submitted as soon as they are due in every mode, which may tear on a 60 Hz display and still cannot show more distinct frames than the panel refreshes. Media still holds video for lip sync, and low-power or high thermal states still wait for a refresh.",
    "开启：视频跟随屏幕刷新率。关闭：所有模式下，新帧一到就绪即提交，可能在 60 Hz 屏幕上出现撕裂，且无法显示超过面板刷新率的不同画面。Media 仍会为唇同步延迟视频，低电量或高温状态下仍会等待刷新。",
    "開啟：視訊跟隨螢幕更新率。關閉：所有模式下，新影格一就緒即提交，可能在 60 Hz 螢幕上出現撕裂，且無法顯示超過面板更新率的不同畫面。Media 仍會為唇同步延遲視訊，低電量或高溫狀態下仍會等待刷新。");
message!(gamepad_refused,
    "This Host does not take a gamepad now. If it runs an earlier version, allow it for this device there or update DeskPane.",
    "此主机目前不接收手柄。如果它是旧版本，请在主机上允许此设备使用手柄，或更新主机上的 DeskPane。",
    "此主機目前不接收手把。如果它是舊版本，請在主機上允許此裝置使用手把，或更新主機上的 DeskPane。");
message!(gamepad_needs_network_video,
    "Gamepad forwarding needs the network video stream and is not available with a capture card connection.",
    "手柄转发需要使用网络画面，采集卡连接暂不支持。",
    "手把轉發需要使用網路畫面，擷取卡連線暫不支援。");
message!(no_clipboard,
    "Host does not support clipboard sync",
    "主机不支持剪贴板同步",
    "主機不支援剪貼簿同步");
message!(sync_text,
    "Sync text and, if supported, images.",
    "同步文本，双方都支持时也同步图片。",
    "同步文字，雙方都支援時也同步圖片。");
message!(next_connection,
    "Applies on next connection",
    "下次连接这台设备时生效",
    "下次連線這台裝置時生效");
message!(video_audio,
    "Video and audio",
    "视频与音频",
    "視訊與音訊");
message!(capture_details,
    "Capture and audio",
    "采集与音频详情",
    "擷取與音訊詳情");
message!(remote_control,
    "Remote control",
    "远程控制",
    "遠端控制");
message!(hide_cursor_control,
    "Hide local pointer during control",
    "远控时隐藏本地光标",
    "遠端控制時隱藏本機遊標");
message!(restore_cursor,
    "Restored when you leave the picture, open controls or switch windows",
    "移出画面、打开控制中心或切换窗口时恢复",
    "移出畫面、開啟控制中心或切換視窗時還原");
message!(forward_keys_hint(keys: Display),
    "Forward system shortcuts ({keys})",
    "转发系统快捷键（{keys}）",
    "轉送系統快速鍵（{keys}）");
message!(forward_keys,
    "Forward system shortcuts",
    "转发系统快捷键",
    "轉送系統快速鍵");
message!(auto_reconnect,
    "Reconnect automatically",
    "断线自动重连",
    "斷線自動重新連線");
message!(reconnect_hint,
    "Retry every 4 seconds after an unexpected disconnect",
    "会话意外断开后，每 4 秒重试一次",
    "工作階段意外中斷後，每 4 秒重試一次");
message!(about_client,
    "About this client",
    "关于此客户端",
    "關於此用戶端");
message!(client_identity(client_name: Display, client_id: Display),
    "Name: {client_name} · Client ID: {client_id}",
    "本机名称：{client_name} · Client ID：{client_id}",
    "本機名稱：{client_name} · Client ID：{client_id}");
message!(network_path,
    "Direct connection or automatic relay",
    "网络传输 · 直连或自动中继",
    "網路傳輸 · 直接連線或自動中繼");
message!(config_path,
    "Settings file: ~/.deskpane/client_hosts.json",
    "配置文件路径：~/.deskpane/client_hosts.json",
    "設定檔路徑：~/.deskpane/client_hosts.json");
message!(copy_address,
    "Copy address",
    "复制地址",
    "複製位址");
message!(copy_success(copy_label: Display),
    "{copy_label} · Done",
    "{copy_label}成功",
    "{copy_label}成功");
message!(unpair,
    "Unpair…",
    "取消配对…",
    "取消配對…");
message!(recent_notifications,
    "Recent notifications",
    "最近通知",
    "最近通知");
message!(empty_notifications,
    "No notifications",
    "暂无通知",
    "目前沒有通知");
message!(pair_host,
    "Pair a new Host",
    "配对新主机",
    "配對新主機");
message!(discover,
    "Discover",
    "自动发现",
    "自動探索");
message!(manual_ip,
    "Manual IP",
    "手动 IP",
    "手動 IP");
message!(discovering,
    "Looking for devices… Check local network access, or use the short number if none appear",
    "正在自动发现局域网设备… 若未发现，请检查本地网络权限或使用短号",
    "自動探索中… 找不到區域網路裝置？請檢查本機網路權限或使用短號");
message!(host_address,
    "Host IP or address",
    "主机 IP / 地址",
    "主機 IP / 位址");
message!(port,
    "Port",
    "端口",
    "連線埠");
message!(cancel_request,
    "Cancel request",
    "取消申请",
    "取消要求");
message!(pairing,
    "Pairing…",
    "配对中…",
    "配對中…");
message!(short_number,
    "Short number",
    "短号",
    "短號");
message!(one_code,
    "Code",
    "码",
    "碼");
message!(code_from_host,
    "Create the code under “Remote access” on the Host.",
    "在主机的“本机被控”页面生成码。",
    "在主機的「本機受控」頁面產生碼。");
message!(approval_hint,
    "No code? Ask someone at the Host to approve. This pairs permanently.",
    "没有码？让主机上的人批准，批准后长期配对。",
    "沒有碼？請主機旁的人核准，核准後長期配對。");
message!(request_approval,
    "Request approval",
    "请求批准",
    "要求核准");
message!(approval_choose,
    "Choose a Host first",
    "请先选择主机",
    "請先選擇主機");
message!(approval_other_network,
    "The Host is not on the same local network, so it cannot approve",
    "主机不在同一局域网内，无法请求批准",
    "主機不在同一區域網路內，無法要求核准");
message!(approval_unsupported,
    "This Host cannot approve requests. Enter a code",
    "此主机不支持批准，请输入码",
    "此主機不支援核准，請輸入碼");
message!(number_invalid,
    "The short number is wrong. Check it",
    "短号有误，请检查",
    "短號有誤，請檢查");
message!(number_unknown,
    "This short number was not found. Check it on the Host",
    "找不到此短号，请在主机上确认",
    "找不到此短號，請在主機上確認");
message!(number_is_code,
    "This is the code. Enter it in the next field",
    "这是码，请填在下一栏",
    "這是碼，請填在下一欄");
message!(code_wrong,
    "The code is wrong, expired or revoked. Check it on the Host or create a new one",
    "码不正确、已过期或已撤销，请在主机上确认或重新生成",
    "碼不正確、已過期或已撤銷，請在主機上確認或重新產生");
message!(code_used,
    "This code has been used. Create a new one on the Host",
    "此码已被使用，请在主机上重新生成",
    "此碼已被使用，請在主機上重新產生");
message!(code_used_retry,
    "This code has been used. If you used it for the last connection, choose “Retry last connection”",
    "此码已被使用。如果是上次连接用的码，请选择“重试上次连接”",
    "此碼已被使用。如果是上次連線用的碼，請選擇「重試上次連線」");
message!(host_busy,
    "The Host is busy. Try again later",
    "主机正忙，请稍后重试",
    "主機忙碌中，請稍後重試");
message!(host_silent,
    "The Host does not answer. Check that it is on, online and has “Remote access” turned on",
    "主机没有响应，请确认它已开机、联网并开启“本机被控”",
    "主機沒有回應，請確認它已開機、連線並開啟「本機受控」");
message!(address_silent,
    "Cannot connect to this address. Check the address, port and firewall",
    "无法连接此地址，请检查地址、端口和防火墙",
    "無法連線到此位址，請檢查位址、連線埠和防火牆");
message!(directory_silent,
    "Short numbers cannot be looked up now. On the same local network, use discovery or a manual IP with the same code",
    "暂时无法查询短号。在同一局域网内可用自动发现或手动 IP，码不变",
    "暫時無法查詢短號。在同一區域網路內可用自動探索或手動 IP，碼不變");
message!(udp_silent(port: Display),
    "The Host answers at this address, but not on UDP port {port}. The network or a firewall may block it. Allow UDP {port}, or use the short number",
    "此地址的主机有响应，但 UDP 端口 {port} 没有响应，可能被网络或防火墙阻止。请允许 UDP {port}，或改用短号",
    "此位址的主機有回應，但 UDP 連接埠 {port} 沒有回應，可能被網路或防火牆阻擋。請允許 UDP {port}，或改用短號");
message!(visit_needs_udp,
    "The code is right, but only TCP gets through on this network, so there would be no picture. The code is still valid: use it on another network, or use a long-term code here",
    "码正确，但此网络只允许 TCP 连接，无法显示画面。这个码仍然有效：请改用别的网络，或在此使用长期配对的码",
    "碼正確，但此網路只允許 TCP 連線，無法顯示畫面。這個碼仍然有效：請改用其他網路，或在此使用長期配對的碼");
message!(visit_needs_udp_unclear,
    "The code is right, but only TCP gets through on this network, so there would be no picture. The Host did not confirm that the code can be used again: try it on another network, or create a new one. A long-term code works here",
    "码正确，但此网络只允许 TCP 连接，无法显示画面。主机没有确认这个码能否再次使用：请换一个网络重试，或重新生成一个码。在此可以使用长期配对的码",
    "碼正確，但此網路只允許 TCP 連線，無法顯示畫面。主機沒有確認這個碼能否再次使用：請換一個網路重試，或重新產生一個碼。在此可以使用長期配對的碼");
message!(paired_without_picture,
    "Paired over TCP. The Host sends no picture or sound this way, but you can use the terminal and files",
    "已通过 TCP 配对。主机不会通过此连接发送画面和声音，可使用终端和文件",
    "已透過 TCP 配對。主機不會透過此連線傳送畫面和聲音，可使用終端機和檔案");
message!(tcp_only,
    "This connection uses TCP. It has only the terminal and files, no picture or sound",
    "此连接使用 TCP，只有终端和文件，没有画面和声音",
    "此連線使用 TCP，只有終端機和檔案，沒有畫面和聲音");
message!(tcp_only_picture,
    "To see the desktop, pair again with a code on a network that allows UDP",
    "要看到桌面，请在允许 UDP 的网络上用新码重新配对",
    "要看到桌面，請在允許 UDP 的網路上用新碼重新配對");
message!(host_without_endpoint,
    "The Host cannot accept codes at the moment. Restart DeskPane there, then try again",
    "主机目前无法接受码。请在主机上重新启动 DeskPane 后重试",
    "主機目前無法接受碼。請在主機上重新啟動 DeskPane 後重試");
message!(not_admitted_nearby,
    "The Host refused before it checked the code. Check that both devices are on the same local network and that “Remote access” is on there, then try again, or use the short number",
    "主机在核对码之前就拒绝了连接。请确认两台设备在同一局域网，且主机已开启“本机被控”，然后重试，或改用短号",
    "主機在核對碼之前就拒絕了連線。請確認兩台裝置在同一區域網路，且主機已開啟「本機受控」，然後重試，或改用短號");
message!(not_admitted_number,
    "The Host refused before it checked the code. Its short number may have changed. Check the number and that “Remote access” is on there, then try again",
    "主机在核对码之前就拒绝了连接，短号可能已更换。请在主机上确认短号，并确认已开启“本机被控”，然后重试",
    "主機在核對碼之前就拒絕了連線，短號可能已更換。請在主機上確認短號，並確認已開啟「本機受控」，然後重試");
message!(not_admitted_address,
    "The Host refused before it checked the code. Check that “Remote access” is on there, then try again, or use the short number",
    "主机在核对码之前就拒绝了连接。请确认主机已开启“本机被控”，然后重试，或改用短号",
    "主機在核對碼之前就拒絕了連線。請確認主機已開啟「本機受控」，然後重試，或改用短號");
message!(not_admitted_retry,
    "The Host refused before it checked the code. Check that “Remote access” is on there, then try again",
    "主机在核对码之前就拒绝了连接。请确认主机已开启“本机被控”，然后重试",
    "主機在核對碼之前就拒絕了連線。請確認主機已開啟「本機受控」，然後重試");
message!(host_full,
    "The code is correct, but the Host has no room for another device or visitor. Remove one on the Host, then try again",
    "码正确，但主机的设备或访客已满。请在主机上移除一个，然后重试",
    "碼正確，但主機的裝置或訪客已滿。請在主機上移除一個，然後重試");
message!(pairing_not_completed,
    "The code is correct, but the Host did not complete the connection. Check that “Remote access” is on there, then try again with a new code",
    "码正确，但主机没有完成配对。请确认主机已开启“本机被控”，然后用新码重试",
    "碼正確，但主機沒有完成配對。請確認主機已開啟「本機受控」，然後用新碼重試");
message!(host_outdated,
    "This Host is older. Update DeskPane on it, then try again",
    "此主机版本较旧，请先更新主机上的 DeskPane，然后重试",
    "此主機版本較舊，請先更新主機上的 DeskPane，然後重試");
message!(host_outdated_nearby,
    "This Host is older. Update it first, or use “Request approval”",
    "此主机版本较旧，请先更新主机，或使用“请求批准”",
    "此主機版本較舊，請先更新主機，或使用「要求核准」");
message!(last_connection_unfinished,
    "The last connection did not finish",
    "上次连接未完成",
    "上次連線未完成");
message!(retry_last_connection,
    "Retry last connection",
    "重试上次连接",
    "重試上次連線");
message!(retry_code_wrong,
    "Enter the code you used last time, or connect again with a new code",
    "请输入上次使用的码，或用新码重新连接",
    "請輸入上次使用的碼，或用新碼重新連線");
message!(retry_code_needed,
    "Enter the code you used last time",
    "请输入上次使用的码",
    "請輸入上次使用的碼");
message!(retry_unknown,
    "The last connection can no longer be restored. Enter the short number and code again",
    "上次连接已无法恢复，请重新输入短号和码",
    "上次連線已無法恢復，請重新輸入短號和碼");
message!(connected_and_saved,
    "Connected. This Host is saved in “My devices”",
    "已连接，此主机已保存到“我的设备”",
    "已連線，此主機已儲存到「我的裝置」");
message!(visit_not_saved,
    "Temporary connection. This Host is not saved. You need a new code after being disconnected for more than 5 minutes",
    "临时连接，不会保存此主机。断开超过 5 分钟后需要新的码",
    "臨時連線，不會儲存此主機。中斷超過 5 分鐘後需要新的碼");
message!(visit_tag,
    "Temporary",
    "临时",
    "臨時");
message!(end_visit,
    "End visit",
    "结束访问",
    "結束存取");
message!(take_over,
    "Take over",
    "接管",
    "接管");
message!(desktop_taken_over,
    "A paired device took over this Host.",
    "已配对设备接管了此主机。",
    "已配對裝置接管了此主機。");
message!(desktop_in_use_later,
    "Another device is using this Host. Try again later",
    "其他设备正在使用此主机，请稍后重试",
    "其他裝置正在使用此主機，請稍後重試");
message!(visit_time_over,
    "The time to reconnect is over. Ask the Host for a new code",
    "重新连接的时间已过，请向主机要一个新的码",
    "重新連線的時間已過，請向主機索取新的碼");
message!(disconnected_from(name: Display),
    "Disconnected from “{name}”",
    "已断开“{name}”",
    "已中斷「{name}」");
message!(visit_time_left(time: Display),
    "You can reconnect within {time}. After that you need a new code.",
    "可在 {time} 内重新连接，之后需要新的码。",
    "可在 {time} 內重新連線，之後需要新的碼。");
message!(visit_time_left_after(time: Display),
    "When that device leaves, you can reconnect within {time}. After that you need a new code.",
    "对方离开后，可在 {time} 内重新连接，之后需要新的码。",
    "對方離開後，可在 {time} 內重新連線，之後需要新的碼。");
message!(desktop_in_use_time(time: Display),
    "Another device is using this Host. You can try again within {time}",
    "其他设备正在使用此主机。{time} 内可以再试",
    "其他裝置正在使用此主機。{time} 內可以再試");
message!(guest_has_desktop(name: Display, host: Display),
    "The temporary visitor “{name}” is using “{host}”.",
    "临时访客“{name}”正在使用“{host}”。",
    "臨時訪客「{name}」正在使用「{host}」。");
message!(take_over_effect,
    "Taking over disconnects them.",
    "接管后，对方会断开。",
    "接管後，對方會中斷。");
message!(confirm_unpair(host_name: Display),
    "Unpair {host_name}?",
    "取消配对 {host_name}？",
    "取消配對 {host_name}？");
message!(unpair_warning,
    "This removes the pairing from this computer and closes any sessions with this device. You’ll need to pair again to reconnect.",
    "将从本机移除此配对，并关闭与这台设备的所有会话。下次连接前需要重新配对。",
    "將從本機移除此配對，並關閉與這台裝置的所有工作階段。下次連線前需要重新配對。");
message!(unpair_changed,
    "This pairing has changed. Cancel and select the device again before unpairing.",
    "此配对已更改。请先取消，再重新选择设备并确认要移除的新配对。",
    "此配對已變更。請先取消，再重新選取裝置並確認要移除的新配對。");
message!(unpair_failed,
    "Couldn’t update the local pairing file. It may be read-only, in use or just changed. Check the device, then try again.",
    "无法更新本地配对文件。文件可能不可写、正在使用或刚被更改。请核对设备后重试。",
    "無法更新本機配對檔案。檔案可能無法寫入、正在使用或剛被變更。請核對裝置後再試。");
message!(do_unpair,
    "Unpair",
    "确认取消配对",
    "確認取消配對");
message!(enable_sharing,
    "No display shared · Turn on sharing on the Host",
    "未共享显示器 · 请在主机上开启桌面共享",
    "未分享顯示器 · 請在主機上開啟桌面分享");
message!(display_on_connect(display: Display),
    "{display} · List available after connection",
    "{display} · 连接后获取列表",
    "{display} · 連線後取得清單");
message!(test_pattern,
    "4K test pattern",
    "4K 测试图",
    "4K 測試圖");
message!(external_input,
    "External input",
    "外部输入",
    "外部輸入");
message!(external_input_name(name: Display),
    "External input · {name}",
    "外部输入 · {name}",
    "外部輸入 · {name}");
message!(no_external_input,
    "No external input detected",
    "未检测到外部输入",
    "未偵測到外部輸入");
message!(desktop_changed,
    "The Host desktop changed or is unavailable. Check for prompts on the Host.",
    "主机桌面已切换或无法访问。请在电脑前查看系统提示。",
    "主機桌面已切換或無法存取。請在電腦前檢視系統提示。");
message!(first_frame,
    "Waiting for the first frame. Check that the selected display is on.",
    "正在等待主机的第一张画面。请确认所选屏幕已亮起。",
    "正在等待主機的第一個影格。請確認所選螢幕已亮起。");
message!(encode_timeout,
    "Video encoding timed out. Restoring video…",
    "主机编码超时。正在重新获取画面…",
    "主機編碼逾時。正在重新取得畫面…");
message!(restoring_video,
    "Restoring video…",
    "主机正在重新获取画面…",
    "主機正在重新取得畫面…");
message!(waiting_stats,
    "Waiting for Host stats",
    "等待主机统计",
    "等待主機統計");
message!(pending,
    "Pending",
    "待测",
    "待測");
message!(connected,
    "Connected",
    "已连接",
    "已連線");
message!(recovering,
    "Reconnecting",
    "断线恢复中",
    "正在重新連線");
message!(exited,
    "Exited",
    "已退出",
    "已結束");
message!(disconnected,
    "Disconnected",
    "已断开",
    "已中斷");
message!(terminal_tab(id: Display),
    "Terminal {id}",
    "终端 {id}",
    "終端機 {id}");
message!(terminal_connecting,
    "Opening a separate encrypted connection",
    "正在建立独立加密连接",
    "正在建立獨立加密連線");
message!(terminal_resumed,
    "Signed in again and restored the terminal",
    "已重新认证并恢复原终端",
    "已重新認證並還原原有的終端機");
message!(terminal_secure,
    "Encrypted · Standard user",
    "独立加密连接，普通用户权限",
    "獨立加密連線，標準使用者權限");
message!(terminal_overflow,
    "Output exceeded the buffer while disconnected. Only recent output is available",
    "断线期间输出超过缓冲上限，仅保留最近部分",
    "斷線期間輸出超過緩衝上限，僅保留最近部分");
message!(shell_exit(code: Display),
    "Shell exited (code {code})",
    "Shell 已结束（退出代码 {code}）",
    "Shell 已結束（結束程式碼 {code}）");
message!(shell_ended(reason: Display),
    "Shell exited: {reason}",
    "Shell 已结束：{reason}",
    "Shell 已結束：{reason}");
message!(resume_after(reason: Display, seconds: Display),
    "{reason}. Retrying in {seconds} s. Input while disconnected will be discarded",
    "{reason}，{seconds} 秒后自动恢复；断线期间的输入不会发送",
    "{reason}，{seconds} 秒後自動還原；斷線期間的輸入不會傳送");
message!(auth_again,
    "Signing in with the paired identity",
    "正在使用已配对身份重新认证",
    "正在使用已配對身分重新認證");
message!(resuming,
    "Restoring terminal",
    "正在恢复原终端",
    "正在還原原有的終端機");
message!(starting_shell,
    "Starting a new shell",
    "正在启动新的 Shell",
    "正在啟動新的 Shell");
message!(input_offline,
    "Terminal disconnected. Input was not sent",
    "终端未连接，输入没有发送",
    "終端機未連線，輸入沒有傳送");
message!(input_large,
    "Input exceeds 1 MiB. Paste in smaller parts",
    "待发送内容超过 1 MiB，本次输入没有发送，请分批粘贴",
    "待傳送內容超過 1 MiB，本次輸入沒有傳送，請分批貼上");
message!(clipboard_empty,
    "No text on the clipboard",
    "剪贴板中没有文字",
    "剪貼簿中沒有文字");
message!(copied,
    "Selection copied",
    "已复制选中内容",
    "已複製選取的內容");
message!(session_title,
    "Open in a browser",
    "在浏览器中打开",
    "在瀏覽器中開啟");
message!(session_detail,
    "Copy a session key and paste it into the DeskPane web page. It lets one browser view and control this desktop once, without pairing, files or terminal.",
    "复制旧版临时密钥并粘贴到 DeskPane 网页。它只让一个浏览器查看和控制本机桌面一次，不会配对，也不含文件和终端。",
    "複製舊版臨時金鑰並貼到 DeskPane 網頁。它只讓一個瀏覽器檢視和控制本機桌面一次，不會配對，也不含檔案和終端機。");
message!(session_secret,
    "Whoever has the key gets in first. Give it only to someone you trust.",
    "谁先拿到谁就能连接，请只交给你信任的人。",
    "誰先拿到誰就能連線，請只交給你信任的人。");
message!(session_create,
    "Create and copy session key",
    "生成并复制旧版临时密钥",
    "產生並複製舊版臨時金鑰");
message!(session_audio_scope,
    "A key with sound lets this browser hear all apps playing through the default output during this session. It does not share the microphone.",
    "带声音的密钥允许浏览器在本次会话中听到通过默认输出播放的所有应用混音。不会共享麦克风。",
    "含聲音的金鑰允許瀏覽器在本次工作階段聽到透過預設輸出播放的所有應用程式混音。不會分享麥克風。");
message!(session_create_audio,
    "Create and copy key with sound",
    "生成并复制带声音的旧版临时密钥",
    "產生並複製含聲音的舊版臨時金鑰");
message!(session_create_again,
    "Copy a new session key",
    "重新生成并复制",
    "重新產生並複製");
message!(session_ready(minutes: Display, seconds: Display),
    "Session key copied. It works once and expires in {minutes}:{seconds:02}.",
    "旧版临时密钥已复制，只能使用一次，{minutes}:{seconds:02} 后失效。",
    "舊版臨時金鑰已複製，只能使用一次，{minutes}:{seconds:02} 後失效。");
message!(session_open(name: Display),
    "In use by {name}",
    "{name} 正在使用",
    "{name} 正在使用");
message!(session_revoke_key,
    "Withdraw key",
    "撤销密钥",
    "撤銷金鑰");
message!(session_end,
    "End all guest sessions",
    "结束所有访客会话",
    "結束所有訪客工作階段");
message!(session_needs_relay,
    "A browser can only connect through a relay, and none is connected. Check the network and the relay setting of this Host.",
    "浏览器只能经中继连接，但目前没有可用的中继。请检查网络和本机的中继设置。",
    "瀏覽器只能經中繼連線，但目前沒有可用的中繼。請檢查網路和本機的中繼設定。");
message!(copy_failed,
    "Could not copy to this computer's clipboard",
    "无法复制到本机剪贴板",
    "無法複製到本機剪貼簿");
message!(copied_text_too_large,
    "The text you copied is too large to sync. The remote clipboard was not changed.",
    "复制的文字过大，无法同步。远端剪贴板未更改。",
    "複製的文字過大，無法同步。遠端剪貼簿未變更。");
message!(copied_image_too_large,
    "The image you copied is too large to sync. The remote clipboard was not changed.",
    "复制的图片过大，无法同步。远端剪贴板未更改。",
    "複製的圖片過大，無法同步。遠端剪貼簿未變更。");
message!(paste_image_too_large,
    "Not pasted: the image you copied is too large to sync. Copy a smaller part of it, or use Paste in the remote app's menu for what is on the remote clipboard.",
    "未粘贴：复制的图片过大，无法同步。请复制较小的部分；如需粘贴远端剪贴板中的内容，请使用远端应用菜单中的“粘贴”。",
    "未貼上：複製的圖片過大，無法同步。請複製較小的部分；如需貼上遠端剪貼簿中的內容，請使用遠端應用程式選單中的「貼上」。");
message!(paste_text_too_large,
    "Not pasted: the text you copied is too large to sync. Copy less text, or use Paste in the remote app's menu for what is on the remote clipboard.",
    "未粘贴：复制的文字过大，无法同步。请减少复制的内容；如需粘贴远端剪贴板中的内容，请使用远端应用菜单中的“粘贴”。",
    "未貼上：複製的文字過大，無法同步。請減少複製的內容；如需貼上遠端剪貼簿中的內容，請使用遠端應用程式選單中的「貼上」。");
message!(paste_not_delivered,
    "Paste canceled. Copy again to retry, or use Paste in the remote app's menu for what's on the remote clipboard.",
    "粘贴已取消。请重新复制后重试。如需粘贴远端剪贴板中的现有内容，请使用远端应用菜单中的“粘贴”。",
    "貼上已取消。請重新複製後再試。如需貼上遠端剪貼簿中的現有內容，請使用遠端應用程式選單中的「貼上」。");
message!(paste_delivery_unconfirmed,
    "Paste canceled. Delivery to the remote clipboard is unconfirmed.",
    "粘贴已取消。尚未确认复制的内容是否已送达远端剪贴板。",
    "貼上已取消。尚未確認複製的內容是否已送達遠端剪貼簿。");
message!(paste_text_stopped,
    "Not pasted: text sync has stopped and resumes after you reconnect. To paste what is already on the remote clipboard, press the paste shortcut again.",
    "未粘贴：文字同步已停止，重新连接后恢复。如需粘贴远端剪贴板中的已有内容，请再按一次粘贴快捷键。",
    "未貼上：文字同步已停止，重新連線後恢復。如需貼上遠端剪貼簿中的現有內容，請再按一次貼上快速鍵。");
message!(paste_waiting,
    "Sending what you copied. It will be pasted when it arrives.",
    "正在发送复制的内容，送达后会自动粘贴。",
    "正在傳送複製的內容，送達後會自動貼上。");
message!(paste_overtaken,
    "Not pasted, because you pressed another key or clicked before the copied content arrived. Paste again.",
    "未粘贴：复制的内容送达前，您按了其他键或点击了鼠标。请重新粘贴。",
    "未貼上：複製的內容送達前，您按了其他按鍵或點按了滑鼠。請重新貼上。");
message!(select_first,
    "Drag to select text first",
    "请先拖动鼠标选择要复制的内容",
    "請先拖曳滑鼠選擇要複製的內容");
message!(reconnect_now,
    "Retry now",
    "立即重连",
    "立即重新連線");
message!(reconnect,
    "Reconnect",
    "重新连接",
    "重新連線");
message!(new_shell,
    "New shell",
    "新建 Shell",
    "新增 Shell");
message!(copy,
    "Copy",
    "复制",
    "複製");
message!(paste,
    "Paste",
    "粘贴",
    "貼上");
message!(seconds(seconds: Display),
    "{seconds} s",
    "{seconds} 秒",
    "{seconds} 秒");
message!(hours_minutes(hours: Display, rem_mins: Display),
    "{hours} h {rem_mins} min",
    "{hours} 小时 {rem_mins} 分",
    "{hours} 小時 {rem_mins} 分");
message!(hours(hours: Display),
    "{hours} h",
    "{hours} 小时",
    "{hours} 小時");
message!(minutes(rem_mins: Display),
    "{rem_mins} min",
    "{rem_mins} 分",
    "{rem_mins} 分");
message!(just_now,
    "Just now",
    "刚刚",
    "剛剛");
message!(today(time: Display),
    "Today {time}",
    "今天 {time}",
    "今天 {time}");
message!(yesterday(time: Display),
    "Yesterday {time}",
    "昨天 {time}",
    "昨天 {time}");
message!(host_state_unreadable(reason: Display),
    "Could not read the remote access settings ({reason})",
    "无法读取本机被控设置（{reason}）",
    "無法讀取本機被控設定（{reason}）");
message!(local_start_failed,
    "Could not start remote access",
    "本机被控功能未能启动",
    "本機被控功能未能啟動");
message!(open_app,
    "Open DeskPane",
    "打开 DeskPane",
    "開啟 DeskPane");
message!(disconnect_visitors,
    "Disconnect visitors",
    "断开来访设备",
    "中斷來訪裝置");
message!(quit_app,
    "Quit DeskPane",
    "退出 DeskPane",
    "結束 DeskPane");
message!(quit_unsaved,
    "Your latest device changes aren’t saved yet",
    "最近的设备更改尚未保存",
    "最近的裝置變更尚未儲存");
message!(quit_unsaved_text,
    "DeskPane is still trying to save them. If you quit now, a device you removed may come back, clipboard sync may turn on again, or a new pairing may be lost.",
    "DeskPane 仍在尝试保存。如果现在退出，已移除的设备可能会重新出现，剪贴板同步可能会再次开启，新的配对也可能丢失。",
    "DeskPane 仍在嘗試儲存。如果現在結束，已移除的裝置可能會重新出現，剪貼簿同步可能會再次開啟，新的配對也可能遺失。");
message!(quit_save_problem(e: Display),
    "The last attempt failed: {e}",
    "上次保存失败：{e}",
    "上次儲存失敗：{e}");
message!(keep_waiting,
    "Keep waiting",
    "继续等待",
    "繼續等待");
message!(quit_anyway,
    "Quit anyway",
    "仍要退出",
    "仍要結束");
message!(sharing_required,
    "Check that the Host allows sharing with this device, then click “Open desktop” again",
    "请确认主机已对此设备启用共享，然后手动点击“进入桌面”",
    "請確認主機已對此裝置啟用分享，然後手動按一下「開啟桌面」");
message!(kde_denied,
    "KDE did not approve sharing or the session ended. Check the Host and reopen the desktop",
    "KDE 未批准共享或会话已结束，请检查主机后手动重新进入桌面",
    "KDE 未核准分享或工作階段已結束，請檢查主機後手動重新開啟桌面");
message!(scene_failed,
    "App preference unchanged. Check that control is on and the same app is in front",
    "应用偏好未更改，请确认控制已启用且前台应用未切换",
    "應用程式偏好未更改，請確認控制已啟用且前景應用程式未切換");
message!(move_failed(path: Display, e: Display),
    "No service found. Could not move existing installation folder {path}: {e}\nClose any programs using this folder and try again.",
    "安装目录 {path} 已存在，但没有对应的服务，且无法移开：{e}\n请确认没有程序正在使用该目录，然后重试。",
    "安裝目錄 {path} 已存在，但沒有對應的服務，且無法移開：{e}\n請確認沒有程式正在使用該目錄，然後重試。");
message!(restore_failed(path: Display, e: Display, backup: Display),
    "Could not restore the previous installation to {path}: {e}\nIt is still at {backup}",
    "无法把原有的安装目录移回 {path}：{e}\n它仍保存在：{backup}",
    "無法把原有的安裝目錄移回 {path}：{e}\n它仍儲存在：{backup}");
message!(other_user(id: Display),
    "DeskPane is running for another user (process {id}). Ask them to quit DeskPane and try again.",
    "另一个用户会话中正在运行 DeskPane（进程 {id}）。请让该用户先退出 DeskPane，然后重试。",
    "另一個使用者工作階段中正在執行 DeskPane（處理程序 {id}）。請讓該使用者先結束 DeskPane，然後重試。");
message!(quit_failed(id: Display),
    "Could not close DeskPane (process {id}). Quit DeskPane and try again.",
    "无法关闭正在运行的 DeskPane（进程 {id}）。请先退出 DeskPane，然后重试。",
    "無法關閉正在執行的 DeskPane（處理程序 {id}）。請先結束 DeskPane，然後重試。");
message!(process_running(id: Display),
    "Service stopped but process {id} is still running",
    "服务已停止，但它的进程 {id} 仍在运行",
    "服務已停止，但它的處理程序 {id} 仍在執行");
message!(app_running(id: Display),
    "DeskPane (process {id}) did not exit",
    "正在运行的 DeskPane（进程 {id}）没有退出",
    "正在執行的 DeskPane（處理程序 {id}）沒有結束");
message!(programs_left(files: Display),
    "Could not restore previous programs. They remain in the installation folder:\n{files}",
    "无法恢复之前的程序，它们仍在安装目录中：\n{files}",
    "無法還原之前的程式，它們仍在安裝目錄中：\n{files}");
message!(service_busy,
    "Wait for the service to finish starting or stopping before updating.",
    "服务正在启动或停止，请等它完成后再更新。",
    "服務正在啟動或停止，請等它完成後再更新。");
message!(files_moved(path: Display),
    "Other files in the installation folder were moved to:\n{path}\nYou can delete them when no longer needed.",
    "安装目录中有不是 DeskPane 放入的文件，已原样移到：\n{path}\n确认不再需要后可以手动删除。",
    "安裝目錄中有不是 DeskPane 放入的檔案，已原樣移到：\n{path}\n確認不再需要後可以手動刪除。");
message!(firewall_failed,
    "Could not update Windows Firewall rules",
    "Windows 防火墙规则操作失败",
    "Windows 防火牆規則操作失敗");
message!(management_busy,
    "Another service operation is in progress",
    "另一个服务管理操作正在进行",
    "另一個服務管理操作正在進行");
message!(already_removed,
    "Service already removed. No changes made.",
    "系统服务已不存在，没有做任何更改。",
    "系統服務已不存在，沒有做任何更改。");
message!(query_failed,
    "Cannot check service",
    "无法查询服务",
    "無法查詢服務");
message!(service_missing,
    "Service not installed",
    "服务未安装",
    "服務未安裝");
message!(waiting_agent,
    "Waiting for desktop agent",
    "等待桌面代理",
    "等待桌面代理");
message!(control_paused,
    "Remote access is off",
    "本机被控已关闭",
    "本機受控已關閉");
message!(terminal_active,
    "Remote terminal active",
    "远程终端使用中",
    "遠端終端機使用中");
message!(service_waiting,
    "Service running · Waiting",
    "服务运行中 · 等待连接",
    "服務執行中 · 等待連線");
message!(copy_ticket_tray,
    "Copy address",
    "复制连接地址",
    "複製連線位址");
message!(disconnect_pause,
    "Turn off remote access",
    "关闭本机被控",
    "關閉本機受控");
message!(minimize_to_tray,
    "Hide in tray",
    "收起到托盘",
    "收起到系統匣");
message!(install_start,
    "Install and start service",
    "安装并启动服务",
    "安裝並啟動服務");
message!(review_request,
    "Review request",
    "查看申请",
    "檢視要求");
message!(pair_request_title,
    "DeskPane · Pairing request",
    "DeskPane · 配对请求",
    "DeskPane · 配對要求");
message!(pair_request_hint,
    "Open “Review request” to compare codes. Only allow devices you recognize.",
    "请打开「查看申请」核对两端标识。仅在确认设备后允许配对。",
    "請開啟「檢視要求」核對兩端識別碼。僅在確認裝置後允許配對。");
message!(network_summary(summary: Display),
    "Network · {summary}",
    "网络连接 · {summary}",
    "網路連線 · {summary}");
message!(review_action,
    "Review request…",
    "查看申请…",
    "檢視要求…");
message!(copy_code,
    "Copy pairing code",
    "复制配对码",
    "複製配對碼");
message!(disconnect_all,
    "Disconnect all",
    "断开所有连接",
    "中斷所有連線");
message!(quit_tray,
    "Quit tray",
    "退出托盘",
    "結束系統匣");
message!(quit_tray_warning,
    "Quitting the tray stops clipboard sync and control alerts. The service stays on. Current connections will close.",
    "退出托盘将停止剪贴板同步和被控提示。已安装的服务会继续运行，当前连接将断开。",
    "結束系統匣將停止剪貼簿同步和被控提示。已安裝的服務會繼續執行，目前連線將中斷。");
message!(pause_warning,
    "Disconnect everyone and turn off remote access? Turning it on again requires administrator approval.",
    "立即断开所有远控并关闭本机被控？重新开启时需要管理员授权。",
    "立即中斷所有遠端控制並關閉本機受控？重新開啟時需要系統管理員授權。");
message!(stop_warning,
    "Stop the service and disconnect everyone? The service will start at next boot.",
    "停止服务并断开所有远控？下次开机将自动启动。",
    "停止服務並中斷所有遠端控制？下次開機將自動啟動。");
message!(remove_warning,
    "Remove the service, its certificate and all pairings?",
    "卸载服务并删除本机服务证书和所有配对？",
    "解除安裝服務並刪除本機服務憑證和所有配對？");
message!(lan_relay,
    "LAN · Relay",
    "局域网·中继",
    "區域網路·中繼");
message!(relay_ready,
    "Relay ready",
    "中继就绪",
    "中繼就緒");
message!(waiting_route,
    "Finding route",
    "等待路由",
    "等待路由");
message!(local_host,
    "Local Host",
    "本机 Host",
    "本機 Host");
message!(control_time(time: Display),
    "Under control   {time}",
    "本机被控中   {time}",
    "本機被控中   {time}");
message!(input_error(error: Display),
    "Input restricted · {error}",
    "输入受限 · {error}",
    "輸入受限 · {error}");
message!(input_clipboard,
    "Input and clipboard",
    "键鼠与剪贴板",
    "鍵盤、滑鼠和剪貼簿");
message!(terminal_count(host: Display, count: Display),
    "{host}   ·   Active terminals: {count}",
    "{host}   ·   {count} 个独立终端正在运行",
    "{host}   ·   {count} 個獨立終端機正在執行");
message!(paired_allowed(host: Display),
    "{host}   ·   Paired devices can control this computer",
    "{host}   ·   已配对设备可远程控制本机",
    "{host}   ·   已配對裝置可遠端控制本機");
message!(check_port(port: Display),
    "Check the console session and TCP port {port}",
    "请检查当前控制台会话及 TCP {port} 端口占用",
    "請檢查目前主控台工作階段及 TCP {port} 連線埠佔用");
message!(start_to_pair,
    "Start the service and turn on remote access to pair using a code",
    "启动服务并开启本机被控后，使用配对码连接本机",
    "啟動服務並開啟本機受控後，使用配對碼連線本機");
message!(no_address,
    "No LAN address available",
    "没有可用的局域网地址",
    "沒有可用的區域網路位址");
message!(network,
    "Network",
    "网络连接",
    "網路連線");
message!(ready,
    "Ready",
    "已就绪",
    "已就緒");
message!(not_enabled,
    "Off",
    "未启用",
    "未啟用");
message!(share_securely,
    "Share pairing details only through a trusted channel.",
    "请仅通过可信渠道分享配对信息。",
    "請僅透過可信任的管道分享配對資訊。");
message!(windows_service,
    "Windows service",
    "Windows 服务",
    "Windows 服務");
message!(waiting_admin,
    "Waiting for administrator…",
    "正在等待管理员操作…",
    "正在等待系統管理員操作…");
message!(autostart,
    "Starts at boot · Management requires UAC approval",
    "开机自启  ·  管理操作需要 UAC 授权",
    "開機自動啟動  ·  管理操作需要 UAC 授權");
message!(peer_request(peer: Display),
    "Pairing request · {peer}",
    "配对请求 · {peer}",
    "配對要求 · {peer}");
message!(expires_seconds(seconds: Display),
    "Expires in {seconds} s",
    "剩余 {seconds} 秒 · 超时后申请失效",
    "剩餘 {seconds} 秒 · 逾時後要求失效");
message!(tray_hint,
    "Reopen from the system tray",
    "关闭窗口后可从系统托盘打开",
    "關閉視窗後可從系統匣開啟");
message!(controlled_title,
    "DeskPane · Under remote control",
    "DeskPane · 本机被控中",
    "DeskPane · 本機被控中");
message!(review_title,
    "Allow this device to control your computer?",
    "允许这台设备远程控制电脑吗？",
    "允許這台裝置遠端控制電腦嗎？");
message!(request_device(name: Display),
    "Device   {name}",
    "申请设备   {name}",
    "要求裝置   {name}");
message!(device_id(id: Display),
    "Device ID   {id}",
    "设备标识   {id}",
    "裝置識別碼   {id}");
message!(verification_code(tag: Display),
    "Verification code   {tag}",
    "核对标识   {tag}",
    "核對識別碼   {tag}");
message!(verify_warning,
    "Compare codes. Deny unknown requests or mismatches.",
    "请与发起端核对。不一致或不认识的申请请拒绝。",
    "請與發起端核對。不一致或不認識的要求請拒絕。");
message!(all_users,
    "This allows control of all users, sign-in and administrator screens.",
    "允许后，该设备可远控所有用户、登录屏幕和管理员桌面。",
    "允許後，該裝置可遠端控制所有使用者、登入螢幕和系統管理員桌面。");
message!(remember_device,
    "This device will not need approval next time.",
    "设备将被记住，以后连接无需再次批准。",
    "裝置將被記住，以後連線無需再次核准。");
message!(expires_auto(seconds: Display),
    "Expires in {seconds} s",
    "还剩 {seconds} 秒 · 超时自动失效",
    "還剩 {seconds} 秒 · 逾時自動失效");
message!(review_admin,
    "Admin review…",
    "以管理员身份审核…",
    "以系統管理員身分審核…");
message!(pair_protocol,
    "Pairing protocols do not match",
    "配对协议不匹配",
    "配對通訊協定不符");
message!(empty_device_name,
    "Device name is empty",
    "设备名称为空",
    "裝置名稱為空");
message!(request_failed,
    "Could not send pairing request",
    "无法发送配对申请",
    "無法傳送配對要求");
message!(discovery_failed,
    "Local network discovery unavailable",
    "局域网发现不可用",
    "區域網路探索不可用");
message!(back,
    "Back",
    "返回",
    "返回");
message!(exit_disconnect,
    "Exit desktop and disconnect",
    "退出桌面并断开主机",
    "結束桌面並中斷主機");
message!(status_aria(signal: Display),
    "Connection status, {signal}",
    "连接状态，{signal}",
    "連線狀態，{signal}");
message!(status_tooltip(signal: Display),
    "Connection status · {signal}",
    "连接状态 · {signal}",
    "連線狀態 · {signal}");
message!(fullscreen,
    "Toggle full screen",
    "切换全屏",
    "切換全螢幕");
message!(fullscreen_hint(key: Display),
    "Toggle full screen ({key})",
    "切换全屏 ({key})",
    "切換全螢幕 ({key})");
message!(controls,
    "Controls",
    "控制中心",
    "控制中心");
message!(controls_hint(key: Display),
    "Controls ({key})",
    "控制中心 ({key})",
    "控制中心 ({key})");
message!(no_signal,
    "No signal",
    "无信号",
    "無訊號");
message!(waiting_video(source: Display),
    "{source} · Waiting for video",
    "{source} · 等待画面",
    "{source} · 等待畫面");
message!(connecting_now,
    "Connecting",
    "正在连接",
    "正在連線");
message!(retry_connection,
    "Retry connection",
    "重试连接",
    "重試連線");
message!(switch_view,
    "View only",
    "切到仅观看",
    "切到僅觀看");
message!(start_control,
    "Take control",
    "开启控制",
    "開啟控制");
message!(no_input,
    "Input unavailable",
    "主机未开放键鼠",
    "主機未開放鍵盤與滑鼠");
message!(controlling,
    "In control",
    "键鼠控制中",
    "鍵盤與滑鼠控制中");
message!(control_on_hold,
    "Control paused",
    "控制暂停",
    "控制暫停");
message!(connection_status,
    "Connection status",
    "连接状态",
    "連線狀態");
message!(video,
    "Video",
    "视频",
    "視訊");
message!(host,
    "Host",
    "主机",
    "主機");
message!(input_devices,
    "Input",
    "键鼠",
    "鍵盤與滑鼠");
message!(duration,
    "Duration",
    "会话时长",
    "工作階段時長");
message!(waiting_audio,
    "Waiting for audio",
    "等待音频",
    "等待音訊");
message!(limit_unsupported,
    "Host cannot limit bandwidth. Saved locally",
    "主机版本不支持限速，设置仅保存到本机",
    "主機版本不支援限速，設定僅儲存到本機");
message!(game_priority,
    "Game favors frame rate over image quality",
    "游戏优先保帧率，带宽不足时降低画质",
    "遊戲優先保影格速率，頻寬不足時降低畫質");
message!(office_priority,
    "Office favors clear text over frame rate",
    "办公优先保文字清晰，带宽不足时降低帧率",
    "辦公優先保文字清晰，頻寬不足時降低影格速率");
message!(media_priority,
    "Media favors quality over frame rate",
    "影音优先保画质，带宽不足时降低帧率",
    "影音優先保畫質，頻寬不足時降低影格速率");
message!(offset(off: Display),
    "Offset {off:+.1} ms",
    "时差 {off:+.1} ms",
    "時差 {off:+.1} ms");
message!(auto_office,
    "Auto · Office (clear text, no extra buffer)",
    "自动 · 当前办公（清晰优先，无额外画面缓冲）",
    "自動 · 目前辦公（清晰優先，無額外畫面緩衝）");
message!(auto_game,
    "Auto · Game detected (low latency)",
    "自动 · 主机识别为游戏（低延迟）",
    "自動 · 主機辨識為遊戲（低延遲）");
message!(auto_relative,
    "Auto · Game (relative mouse)",
    "自动 · 当前游戏低延迟（相对鼠标）",
    "自動 · 目前遊戲低延遲（相對滑鼠）");
message!(auto_media,
    "Auto · Media detected (smooth sync)",
    "自动 · 主机识别为影音（平滑音画对齐）",
    "自動 · 主機辨識為影音（平滑音畫對齊）");
message!(auto_sync,
    "Auto · Media (smooth sync)",
    "自动 · 当前影音同步（平滑音画对齐）",
    "自動 · 目前影音同步（平滑音畫對齊）");
message!(locked_game,
    "Game (no extra video buffer)",
    "已锁定游戏模式（零额外画面缓冲）",
    "已鎖定遊戲模式（零額外畫面緩衝）");
message!(locked_media,
    "Media (limited buffer)",
    "已锁定影音模式（有上限平滑缓冲）",
    "已鎖定影音模式（有上限平滑緩衝）");
message!(hardware_decode,
    "Hardware decoding · Low-latency audio",
    "硬件解码视频 · 低延迟网络音频",
    "硬體解碼視訊 · 低延遲網路音訊");
message!(connecting_av,
    "Connecting video and audio…",
    "正在连接视频和音频…",
    "正在連線視訊和音訊…");
message!(start_connected,
    "Network video · Starts on connection",
    "已选网络视频，连接主机后自动开始串流",
    "已選網路視訊，連線主機後自動開始串流");
message!(switch_source,
    "Connected · Switch video sources anytime",
    "已连接主机，可随时在采集卡与网络视频间切换",
    "已連線主機，可隨時在擷取卡與網路視訊間切換");
message!(click_video,
    "Choose “Network video” to start the stream",
    "点击「网络视频」将自动连接并开始串流",
    "按一下「網路視訊」將自動連線並開始串流");
message!(picture,
    "Picture",
    "画面",
    "畫面");
message!(fit,
    "Fit window",
    "适应窗口",
    "符合視窗大小");
message!(actual_pixels,
    "Actual pixels",
    "原始像素",
    "原始像素");
message!(one_to_one,
    "1 : 1 Actual pixels",
    "1 : 1 原始像素",
    "1 : 1 原始像素");
message!(brightness,
    "Brightness",
    "亮度",
    "亮度");
message!(toggle_mute,
    "Toggle mute",
    "切换静音",
    "切換靜音");
message!(quality,
    "Quality",
    "音质",
    "音質");
message!(quality_label(label: Display),
    "Quality {label}",
    "音质 {label}",
    "音質 {label}");
message!(pcm_hint,
    "Saved per Host · Lossless PCM on direct LAN only",
    "按主机保存 · 仅在确认局域网直连时使用无损 PCM",
    "依主機儲存 · 僅在確認區域網路直接連線時使用無損 PCM");
message!(sync_mode,
    "Sync mode",
    "同步模式",
    "同步模式");
message!(auto_sync_label,
    "Auto sync",
    "自动同步",
    "自動同步");
message!(game_mode,
    "Game mode",
    "游戏模式",
    "遊戲模式");
message!(media_mode,
    "Media mode",
    "影音模式",
    "影音模式");
message!(forget,
    "Forget",
    "取消记忆",
    "取消記憶");
message!(remember_app,
    "Remember scene for this app · Auto only",
    "记住当前应用 · 仅在自动模式下生效",
    "記住目前應用程式 · 僅在自動模式下生效");
message!(current_app(label: Display),
    "Current app {label}",
    "当前应用 {label}",
    "目前應用程式 {label}");
message!(bitrate,
    "Max video bitrate",
    "最大视频码率",
    "最大視訊位元率");
message!(bitrate_label(label: Display),
    "Max video bitrate {label}",
    "最大视频码率 {label}",
    "最大視訊位元率 {label}");
message!(bitrate_hint(max: Display),
    "Per Host · 2–{max} Mbps · Adapts to bandwidth",
    "按主机保存 · 2–{max} Mbps · 随可用带宽自动调整",
    "依主機儲存 · 2–{max} Mbps · 隨可用頻寬自動調整");
message!(bitrate_auto_value(mbps: Display),
    "Auto · Start {mbps} Mbps",
    "自动 · 起点 {mbps} Mbps",
    "自動 · 起點 {mbps} Mbps");
message!(bitrate_cap_value(mbps: Display),
    "Cap · {mbps} Mbps",
    "上限 · {mbps} Mbps",
    "上限 · {mbps} Mbps");
message!(bitrate_mode_auto,
    "Auto (no cap)",
    "自动（不设上限）",
    "自動（不設上限）");
message!(bitrate_mode_cap,
    "Manual cap",
    "手动上限",
    "手動上限");
message!(bitrate_recommended_hint(rec: Display, max: Display),
    "Recommended {rec} Mbps · Slider adjusts Auto start only (no fixed cap); use Manual cap or a preset to limit bandwidth (2–{max} Mbps)",
    "推荐 {rec} Mbps · 滑块仅调自动起点（不设死上限）；如需限流请点“手动上限”或下方档位（2–{max} Mbps）",
    "建議 {rec} Mbps · 滑桿僅調自動起點（不設死上限）；如需限流請點「手動上限」或下方檔位（2–{max} Mbps）");
message!(bitrate_manual_hint(rec: Display, cap: Display, max: Display),
    "Recommended {rec} Mbps · Manual cap active (max {cap} Mbps) · Switch to Auto to remove cap (2–{max} Mbps)",
    "推荐 {rec} Mbps · 已设手动上限（不超过 {cap} Mbps）· 切回自动可解除上限（2–{max} Mbps）",
    "建議 {rec} Mbps · 已設手動上限（不超過 {cap} Mbps）· 切回自動可解除上限（2–{max} Mbps）");
message!(frame_rate,
    "Frame rate",
    "帧率",
    "影格速率");
message!(frame_rate_label(label: Display),
    "Frame rate {label}",
    "帧率 {label}",
    "影格速率 {label}");
message!(follow_display,
    "Follow display",
    "跟随屏幕",
    "跟隨螢幕");
message!(frame_rate_custom,
    "Custom",
    "自定义",
    "自訂");
message!(frame_rate_custom_range_error(min: Display, max: Display),
    "Enter a value between {min} and {max} fps",
    "请输入 {min}–{max} 之间的帧率",
    "請輸入 {min}–{max} 之間的影格速率");
message!(fps_value(fps: Display),
    "{fps} fps",
    "{fps} fps",
    "{fps} fps");
message!(effective_fps(fps: Display),
    "Active {fps} fps",
    "生效 {fps} fps",
    "生效 {fps} fps");
message!(frame_rate_hint(hz: Display),
    "Per Host · Follow display ({hz} Hz)",
    "按主机保存 · 跟随当前屏幕（{hz} Hz）",
    "依主機儲存 · 跟隨目前螢幕（{hz} Hz）");
message!(frame_rate_fixed(fps: Display),
    "Per Host · Fixed at {fps} fps",
    "按主机保存 · 固定 {fps} fps",
    "依主機儲存 · 固定 {fps} fps");
message!(frame_rate_minimum(fps: Display),
    "Follow display · Minimum {fps} fps",
    "跟随屏幕 · 最低 {fps} fps",
    "跟隨螢幕 · 最低 {fps} fps");
message!(frame_rate_requested(fps: Display),
    "Requested {fps} fps",
    "请求 {fps} fps",
    "請求 {fps} fps");
message!(frame_rate_start_request(fps: Display),
    "Start request {fps} fps",
    "开流请求 {fps} fps",
    "啟動串流時請求 {fps} fps");
message!(frame_rate_restart,
    "Changes apply at the next stream start",
    "更改将在下次开流时应用",
    "變更將於下次啟動串流時套用");
message!(input,
    "Input",
    "输入",
    "輸入");
message!(hide_local,
    "Hide local pointer (use remote)",
    "隐藏本地光标（远端光标）",
    "隱藏本機遊標（遠端遊標）");
message!(hide_pointer,
    "Hide local pointer",
    "隐藏本地光标",
    "隱藏本機遊標");
message!(relative_game,
    "Relative mouse (game)",
    "相对鼠标（游戏）",
    "相對滑鼠（遊戲）");
message!(relative_mouse,
    "Relative mouse",
    "相对鼠标",
    "相對滑鼠");
message!(show_stats,
    "Show performance stats",
    "显示性能统计",
    "顯示效能統計");
message!(stats_mode_minimal,
    "Minimal",
    "极简",
    "極簡");
message!(stats_mode_normal,
    "Normal",
    "普通",
    "普通");
message!(stats_mode_detailed,
    "Detailed",
    "详细",
    "詳細");
message!(stats_position,
    "Position",
    "显示位置",
    "顯示位置");
message!(stats_pos_top_left,
    "Top Left",
    "左上",
    "左上");
message!(stats_pos_top_center,
    "Top",
    "顶部",
    "頂部");
message!(stats_pos_top_right,
    "Top Right",
    "右上",
    "右上");
message!(stats_pos_left_center,
    "Left",
    "左侧",
    "左側");
message!(stats_pos_right_center,
    "Right",
    "右侧",
    "右側");
message!(stats_pos_bottom_left,
    "Bottom Left",
    "左下",
    "左下");
message!(stats_pos_bottom_center,
    "Bottom",
    "底部",
    "底部");
message!(stats_pos_bottom_right,
    "Bottom Right",
    "右下",
    "右下");
message!(stats_latency(ms: Display),
    "Latency {ms} ms",
    "延迟 {ms} ms",
    "延遲 {ms} ms");
message!(stats_latency_pending,
    "Latency —",
    "延迟 —",
    "延遲 —");
message!(stats_minimal_display(fps: Display),
    "Display {fps} fps",
    "显示 {fps} fps",
    "顯示 {fps} fps");
message!(stats_normal_cap(mode: Display, cap: Display),
    "{mode} · Cap {cap} fps",
    "{mode} · 上限 {cap} fps",
    "{mode} · 上限 {cap} fps");
message!(stats_normal_rates(host: Display, sent: Display, displayed: Display),
    "Host {host} · Sent {sent} · Display {displayed} fps",
    "主机画面 {host} · 发送 {sent} · 显示 {displayed} fps",
    "主機畫面 {host} · 傳送 {sent} · 顯示 {displayed} fps");
message!(stats_detail_cap(fps: Display, rate: Display),
    "Cap {fps} fps · Enc {rate} Mbps",
    "上限 {fps} fps · 当前编码 {rate} Mbps",
    "上限 {fps} fps · 目前編碼 {rate} Mbps");
message!(stats_detail_cap_unknown,
    "Cap —",
    "上限 —",
    "上限 —");
message!(stats_detail_host_sent(host: Display, sent: Display),
    "Host {host} · Sent {sent} fps",
    "主机画面 {host} · 发送 {sent} fps",
    "主機畫面 {host} · 傳送 {sent} fps");
message!(stats_detail_bitrate(send: Display, peak: Display, recv: Display),
    "Tx {send} (Peak {peak}) · Rx {recv} Mbps",
    "发 {send}（峰 {peak}）· 收 {recv} Mbps",
    "傳 {send}（峰 {peak}）· 收 {recv} Mbps");
message!(stats_detail_bitrate_recv_only(recv: Display),
    "Tx — · Rx {recv} Mbps",
    "发 — · 收 {recv} Mbps",
    "傳 — · 收 {recv} Mbps");
message!(stats_detail_skips(skips: Display, drops: Display),
    "Skip {skips} · Drop {drops}",
    "跳过 {skips} · 丢弃 {drops}",
    "跳過 {skips} · 捨棄 {drops}");
message!(stats_detail_fps(decoded: Display, submitted: Display, displayed: Display),
    "Dec {decoded} · Sub {submitted} · Display {displayed} fps",
    "解码 {decoded} · 提交 {submitted} · 显示 {displayed} fps",
    "解碼 {decoded} · 提交 {submitted} · 顯示 {displayed} fps");
message!(stats_detail_gap(max: Display, long: Display),
    "Max gap {max} ms · Long {long}",
    "最长间隔 {max} ms · 长间隔 {long}",
    "最長間隔 {max} ms · 長間隔 {long}");
message!(stats_detail_losses(drops: Display, gaps: Display),
    "Dec drops {drops} · Gaps {gaps}",
    "解码丢帧 {drops} · 缺口 {gaps}",
    "解碼掉格 {drops} · 缺口 {gaps}");
message!(stats_detail_sync(mode: Display, video: Display, audio: Display),
    "Sync {mode} · Buf {video:.0}/{audio:.0} ms",
    "同步 {mode} · 缓冲 {video:.0}/{audio:.0} ms",
    "同步 {mode} · 緩衝 {video:.0}/{audio:.0} ms");
message!(stats_detail_offset(off: Display, unc: Display),
    "Offset {off} ±{unc:.0} ms",
    "时差 {off} ±{unc:.0} ms",
    "時差 {off} ±{unc:.0} ms");
message!(stats_detail_offset_unknown(state: Display),
    "Offset — · {state}",
    "时差 — · {state}",
    "時差 — · {state}");
message!(exit_desktop,
    "Exit desktop",
    "退出桌面",
    "結束桌面");
message!(local_view,
    "Local",
    "本地观看",
    "本機觀看");
message!(unstable,
    "Unstable",
    "不稳定",
    "不穩定");
message!(video_receive_rate(rate: Display),
    "Received {rate:.1} Mbps",
    "接收 {rate:.1} Mbps",
    "接收 {rate:.1} Mbps");
message!(stream_frame_rates(host: Display, sent: Display, decode: Display, display: Display),
    "Host {host}  ·  Sent {sent}  ·  Decode {decode:.1}  ·  Display {display} fps",
    "主机画面 {host}  ·  发送 {sent}  ·  解码 {decode:.1}  ·  显示 {display} fps",
    "主機畫面 {host}  ·  傳送 {sent}  ·  解碼 {decode:.1}  ·  顯示 {display} fps");
message!(rtt_change(ms: Display),
    "Latency change {ms} ms",
    "延迟波动 {ms} ms",
    "延遲波動 {ms} ms");
message!(quic_tx_loss(count: Display),
    "QUIC send losses since last probe {count}",
    "上次探测以来 QUIC 发送丢包 {count}",
    "上次探測以來 QUIC 傳送遺失封包 {count}");
message!(good,
    "Good",
    "良好",
    "良好");
message!(connected_no_desktop,
    "Connected · No shared desktop",
    "已连接主机，当前未共享桌面",
    "已連線到主機，目前未分享桌面");
message!(starting_video(host_name: Display),
    "Connecting to {host_name} and starting network video…",
    "正在连接 {host_name} 并启动网络视频…",
    "正在連線 {host_name} 並啟動網路視訊…");
message!(waiting_host,
    "Waiting for Host video…",
    "正在等待主机画面…",
    "正在等待主機畫面…");
message!(video_selected,
    "Network video selected · Waiting for Host",
    "已选网络视频，等待连接主机",
    "已選網路視訊，等待連線主機");
message!(share_or_terminal,
    "Enable sharing on the Host or open a terminal from Home (separate permission required)",
    "请在主机上开启共享，或返回主窗口打开独立终端（需另行授权）",
    "請在主機上開啟分享，或返回主視窗開啟獨立終端機（需另行授權）");
message!(switch_controls,
    "Change video source in Controls",
    "可在控制中心切换视频源",
    "可在控制中心切換視訊來源");
message!(switch_settings,
    "Change video source in Controls or device settings",
    "可在控制中心或设备设置切换视频源",
    "可在控制中心或裝置設定切換視訊來源");
message!(desktop_in_use_retrying,
    "The desktop is in use, perhaps still by your own last connection. DeskPane keeps trying for a few seconds",
    "桌面正在使用，也可能是你上次的连接还没有结束。几秒内会继续重试",
    "桌面正在使用，也可能是你上次的連線還沒有結束。幾秒內會繼續重試");
message!(visit_retrying,
    "DeskPane keeps trying for a few seconds",
    "几秒内会继续重试",
    "幾秒內會繼續重試");
message!(stop_retrying,
    "Stop",
    "停止",
    "停止");
message!(connecting_name(host_name: Display),
    "Connecting to {host_name}…",
    "正在连接 {host_name}…",
    "正在連線 {host_name}…");
message!(retry,
    "Retry",
    "重试",
    "重試");
message!(press,
    "Press",
    "按",
    "按");
message!(release_hint(space: Display, computer: Display),
    "to return control to {space}{computer}",
    "把鼠标键盘交还给{space}{computer}",
    "把滑鼠與鍵盤交還給{space}{computer}");
message!(close_controls,
    "Close controls",
    "关闭控制中心",
    "關閉控制中心");
message!(exit_fullscreen,
    "Exit full screen",
    "退出全屏",
    "離開全螢幕");
message!(language,
    "Language",
    "语言",
    "語言");
message!(system_language,
    "Follow system",
    "跟随系统",
    "跟隨系統");
message!(simplified,
    "简体中文",
    "简体中文",
    "简体中文");
message!(traditional,
    "繁體中文",
    "繁體中文",
    "繁體中文");
message!(language_save_failed,
    "Couldn’t save the language setting",
    "无法保存语言设置",
    "無法儲存語言設定");
message!(linux_host_detail,
    "Runs with your user rights · Stops when you quit DeskPane",
    "以当前用户权限运行 · 退出 DeskPane 即停止",
    "以目前使用者權限執行 · 結束 DeskPane 即停止");
message!(macos_host_detail,
    "Runs with your user rights · Stops when you quit DeskPane",
    "以当前用户权限运行 · 退出 DeskPane 即停止",
    "以目前使用者權限執行 · 結束 DeskPane 即停止");
message!(macos_permissions_title,
    "Mac permissions",
    "Mac 权限",
    "Mac 權限");
message!(macos_screen_recording_missing,
    "Screen Recording is not granted. The desktop is not shared, and remote keyboard and mouse stay off.",
    "尚未授予屏幕录制权限。桌面不会被共享，远程键盘和鼠标保持关闭。",
    "尚未授予螢幕錄製權限。桌面不會被共享，遠端鍵盤和滑鼠保持關閉。");
message!(macos_screen_recording_ok,
    "Screen Recording is on",
    "已允许屏幕录制",
    "已允許螢幕錄製");
message!(macos_accessibility_missing,
    "Accessibility is not granted. Remote keyboard and mouse stay off.",
    "尚未授予辅助功能权限。远程键盘和鼠标保持关闭。",
    "尚未授予輔助使用權限。遠端鍵盤和滑鼠保持關閉。");
message!(macos_accessibility_ok,
    "Accessibility is on",
    "已允许辅助功能",
    "已允許輔助使用");
message!(macos_open_screen_recording,
    "Open Screen Recording settings",
    "打开屏幕录制设置",
    "開啟螢幕錄製設定");
message!(macos_open_accessibility,
    "Open Accessibility settings",
    "打开辅助功能设置",
    "開啟輔助使用設定");
message!(macos_audio_ready,
    "System audio can be shared, without this app’s own sound",
    "可以共享系统音频，不包含本应用自己的声音",
    "可以共享系統音訊，不包含這個 App 自己的聲音");
message!(macos_audio_unavailable,
    "System audio is not available",
    "系统音频不可用",
    "系統音訊無法使用");
message!(macos_permissions_both_ok,
    "Screen Recording and Accessibility are both on.",
    "屏幕录制和辅助功能都已允许。",
    "螢幕錄製和輔助使用都已允許。");
message!(system_sharing,
    "System sharing",
    "系统共享",
    "系統分享");
message!(system_sharing_set_up,
    "Set up",
    "设置",
    "設定");
message!(system_sharing_set_up_again,
    "Set up again",
    "重新设置",
    "重新設定");
message!(system_sharing_checking,
    "Checking…",
    "正在检查…",
    "正在檢查…");
message!(system_sharing_busy,
    "Setting up system sharing…",
    "正在设置系统共享…",
    "正在設定系統分享…");
message!(system_sharing_missing_status,
    "Not set up",
    "未设置",
    "未設定");
message!(system_sharing_done_status,
    "Set up",
    "已设置",
    "已設定");
message!(system_sharing_unsupported_status,
    "Not supported",
    "不支持",
    "不支援");
message!(system_sharing_missing_detail,
    "Allow paired devices to see and control all screens without another prompt. This applies to all DeskPane profiles in this KDE account.",
    "允许已配对设备直接查看和控制所有屏幕，不再弹窗确认。此 KDE 账户的所有 DeskPane 配置共用授权。",
    "允許已配對裝置直接檢視和控制所有螢幕，不再彈出視窗確認。此 KDE 帳號的所有 DeskPane 設定共用授權。");
message!(system_sharing_done_detail,
    "Paired devices can see and control this desktop, including all screens. Reconnect if the display layout changes.",
    "已配对设备可直接查看和控制桌面，包括所有屏幕。显示布局变化后请重新连接。",
    "已配對裝置可直接檢視和控制桌面，包括所有螢幕。顯示配置變更後請重新連線。");
message!(sharing_revoke,
    "Revoke access",
    "撤销授权",
    "撤銷授權");
message!(sharing_retry_revoke,
    "Retry revocation",
    "重试撤销",
    "重試撤銷");
message!(sharing_incomplete,
    "Sharing setup was interrupted or KDE could not confirm revocation. Revoke access or set up System sharing again on the Linux computer.",
    "设置中断或 KDE 未确认撤销。请在 Linux 电脑上撤销授权或重新设置系统共享。",
    "設定中斷或 KDE 未確認撤銷。請在 Linux 電腦上撤銷授權或重新設定系統分享。");
message!(sharing_busy_elsewhere,
    "Another DeskPane instance is using the sharing settings. Try again shortly.",
    "另一个 DeskPane 正在使用共享设置，请稍后重试。",
    "另一個 DeskPane 正在使用分享設定，請稍後再試。");
message!(sharing_identity_error,
    "KDE could not identify DeskPane. Set up System sharing again on the Linux computer.",
    "KDE 无法识别 DeskPane，请在 Linux 电脑上重新设置系统共享。",
    "KDE 無法識別 DeskPane，請在 Linux 電腦上重新設定系統分享。");
message!(sharing_portal_error,
    "The KDE portal is unavailable. Check xdg-desktop-portal and its KDE backend on the Linux computer, then retry setup.",
    "KDE 门户不可用，请在 Linux 电脑上检查 xdg-desktop-portal 和 KDE 后端，然后重试设置。",
    "KDE 入口無法使用，請在 Linux 電腦上檢查 xdg-desktop-portal 和 KDE 後端，然後重試設定。");
message!(sharing_timeout,
    "The KDE portal timed out. Retry System sharing setup on the Linux computer.",
    "KDE 门户响应超时，请在 Linux 电脑上重试系统共享设置。",
    "KDE 入口回應逾時，請在 Linux 電腦上重試系統分享設定。");
message!(sharing_no_frame,
    "No desktop frame arrived. Check PipeWire on the Linux computer and set up System sharing again.",
    "没有收到桌面画面。请在 Linux 电脑上检查 PipeWire 并重新设置系统共享。",
    "沒有收到桌面畫面。請在 Linux 電腦上檢查 PipeWire 並重新設定系統分享。");
message!(system_sharing_wanted,
    "A paired device tried to open this desktop. Set up system sharing so it can connect.",
    "有已配对设备尝试打开此桌面，请先设置系统共享。",
    "有已配對裝置嘗試開啟此桌面，請先設定系統分享。");
message!(system_sharing_last_failed,
    "The last attempt to share the desktop failed. Set up system sharing again to fix it.",
    "上次共享桌面失败，请重新设置系统共享。",
    "上次分享桌面失敗，請重新設定系統分享。");
message!(sharing_without_network_video,
    "Network video is unavailable right now, so the desktop cannot be shared.",
    "当前网络视频不可用，无法共享桌面。",
    "目前網路視訊不可用，無法分享桌面。");
message!(sharing_gaming_mode,
    "The desktop cannot be shared in Gaming Mode. Switch to Desktop Mode and start DeskPane there.",
    "游戏模式下不能共享桌面。请切换到桌面模式，并在那里启动 DeskPane。",
    "遊戲模式下無法分享桌面。請切換到桌面模式，並在那裡啟動 DeskPane。");
message!(sharing_x11,
    "The desktop cannot be shared in an X11 session. Sign in to a KDE Plasma session on Wayland.",
    "X11 会话不能共享桌面。请登录 KDE Plasma 的 Wayland 会话。",
    "X11 工作階段無法分享桌面。請登入 KDE Plasma 的 Wayland 工作階段。");
message!(sharing_other_desktop,
    "The desktop can only be shared from a KDE Plasma session on Wayland.",
    "只有 KDE Plasma 的 Wayland 会话可以共享桌面。",
    "只有 KDE Plasma 的 Wayland 工作階段可以分享桌面。");
message!(sharing_root,
    "The desktop cannot be shared as root. Start DeskPane as an ordinary user.",
    "不能以 root 身份共享桌面。请以普通用户启动 DeskPane。",
    "無法以 root 身分分享桌面。請以一般使用者啟動 DeskPane。");
message!(earlier_pairings(names: Display, dir: Display),
    "Paired with an earlier version and not known here: {names}. Pair them again to use them. Their old records in {dir} were not changed.",
    "以下设备是与旧版本配对的，这里没有它们的记录：{names}。需要重新配对才能使用。{dir} 中的旧记录没有改动。",
    "以下裝置是與舊版本配對的，這裡沒有它們的記錄：{names}。需要重新配對才能使用。{dir} 中的舊記錄沒有變更。");
message!(sharing_terminals_work,
    "Terminals and file transfer still work.",
    "终端和文件传输仍可使用。",
    "終端機和檔案傳輸仍可使用。");
message!(desktop_needs_connection_code,
    "Pair again with the short number and a code to share the desktop",
    "用短号和码重新配对后才能共享桌面",
    "使用短號和碼重新配對後才能分享桌面");
message!(another_host_runs,
    "Another DeskPane Host is already running on this computer. Quit it first.",
    "本机已有另一个 DeskPane 主机在运行，请先退出它。",
    "本機已有另一個 DeskPane 主機在執行，請先結束它。");
message!(pairings_unreadable(dir: Display, error: Display),
    "The pairings in {dir} cannot be read, so remote access was not started: {error}",
    "无法读取 {dir} 中的配对记录，因此没有开启本机被控：{error}",
    "無法讀取 {dir} 中的配對記錄，因此沒有開啟本機受控：{error}");
message!(kde_permission_failed,
    "KDE did not confirm the change. Try again.",
    "KDE 没有确认这项更改，请重试。",
    "KDE 沒有確認這項變更，請再試一次。");
message!(kde_entry_refused(file: Display),
    "KDE does not recognize DeskPane, so it cannot be told to always allow sharing. Rename or remove {file}, then turn remote access off and on again.",
    "KDE 无法识别 DeskPane，因此不能设置始终允许。请重命名或删除 {file}，然后停止本机被控并重新开启。",
    "KDE 無法識別 DeskPane，因此不能設定一律允許。請重新命名或刪除 {file}，然後停止本機受控並重新開啟。");
message!(kde_entry_missing(file: Display),
    "KDE does not recognize DeskPane, because {file} could not be created. Allow DeskPane to write there, then turn remote access off and on again.",
    "无法创建 {file}，因此 KDE 不能识别 DeskPane。请允许 DeskPane 写入该位置，然后停止本机被控并重新开启。",
    "無法建立 {file}，因此 KDE 不能識別 DeskPane。請允許 DeskPane 寫入該位置，然後停止本機受控並重新開啟。");
message!(sharing_components,
    "The screen could not be captured. Install Python GObject, the GStreamer PipeWire plugin and FFmpeg.",
    "无法采集屏幕。请安装 Python GObject、GStreamer 的 PipeWire 插件和 FFmpeg。",
    "無法擷取螢幕。請安裝 Python GObject、GStreamer 的 PipeWire 外掛程式和 FFmpeg。");
message!(sharing_setup_failed,
    "The desktop could not be shared. Try again.",
    "无法共享桌面，请重试。",
    "無法分享桌面，請再試一次。");
message!(sharing_old_portal,
    "The desktop portal of this system is too old for system sharing. Update the system.",
    "本机的桌面门户版本过旧，不支持系统共享。请更新系统。",
    "本機的桌面入口版本過舊，不支援系統分享。請更新系統。");
message!(system_sharing_required,
    "Set up “System sharing” on the Linux computer first. It is under “Remote access” in DeskPane there",
    "需要先在这台 Linux 电脑的“本机被控”里设置“系统共享”",
    "需要先在這台 Linux 電腦的「本機受控」裡設定「系統分享」");
message!(system_sharing_failed,
    "The Linux desktop could not be shared. Set up “System sharing” again under “Remote access” there",
    "无法共享这台 Linux 电脑的桌面，请在它的“本机被控”里重新设置“系统共享”",
    "無法分享這台 Linux 電腦的桌面，請在它的「本機受控」裡重新設定「系統分享」");
message!(system_sharing_unsupported,
    "This Linux desktop cannot be shared. It needs KDE Plasma on Wayland. Terminals and files still work",
    "这台 Linux 电脑的当前桌面不支持共享，需要 KDE Plasma 的 Wayland 会话。终端和文件仍可使用",
    "這台 Linux 電腦的目前桌面不支援分享，需要 KDE Plasma 的 Wayland 工作階段。終端機和檔案仍可使用");
message!(system_sharing_connection_code,
    "This device was paired by address, which cannot show a Linux desktop. Unpair it and pair again with the short number and a code",
    "这台设备是用地址配对的，不能查看 Linux 桌面。请取消配对，再用短号和码重新配对",
    "這台裝置是用位址配對的，無法檢視 Linux 桌面。請取消配對，再用短號和碼重新配對");
message!(close_ends_sessions,
    "Quitting DeskPane ends all sessions and terminals. With a system tray, closing the window keeps them running.",
    "退出 DeskPane 将结束所有会话和终端。有系统托盘时，关闭窗口后仍会继续运行。",
    "結束 DeskPane 將結束所有工作階段和終端機。有系統匣時，關閉視窗後仍會繼續執行。");
message!(capture_audio_failed,
    "Cannot capture audio. Check your input device",
    "无法采集音频，请检查输入设备",
    "無法擷取音訊，請檢查輸入裝置");
message!(playback_failed,
    "Cannot play audio. Check your output device",
    "无法播放音频，请检查输出设备",
    "無法播放音訊，請檢查輸出裝置");
message!(service_changed,
    "Another user changed the service state. Their change was kept",
    "其他用户更改了服务状态，已保留该更改",
    "其他使用者已變更服務狀態，已保留該變更");
message!(agent_stopped,
    "Service stopped while starting the desktop agent",
    "服务在桌面代理启动时停止",
    "桌面代理啟動時服務已停止");
message!(agent_not_verified,
    "Previous service restarted but its desktop agent could not be verified",
    "旧版服务已重启，但无法验证桌面代理",
    "舊版服務已重新啟動，但無法驗證桌面代理");
message!(agent_not_ready,
    "The service could not confirm that the desktop agent is ready",
    "服务无法确认桌面代理已就绪",
    "服務無法確認桌面代理已就緒");
message!(image_not_verified,
    "Could not verify the previous service executable",
    "无法验证原服务程序",
    "無法驗證原服務程式");
message!(update_failed(details: Display),
    "Service update failed:\n{details}",
    "服务更新失败：\n{details}",
    "服務更新失敗：\n{details}");
message!(identity_invalid,
    "Client identity does not match",
    "客户端身份不符",
    "用戶端身分不符");
message!(invalid_request,
    "Unexpected connection request",
    "连接请求异常",
    "連線要求異常");
message!(pairing_verification_failed,
    "The Host cannot verify saved pairings",
    "主机无法验证保存的配对",
    "主機無法驗證已儲存的配對");
message!(invalid_token,
    "Pair this device again. Its pairing has expired or was removed",
    "配对已失效或已删除，请重新配对",
    "配對已失效或已刪除，請重新配對");
message!(only_terminals,
    "This Host only accepts terminals. Update DeskPane on that computer and set up “System sharing” under “Remote access”",
    "此主机仅允许终端连接。请更新对方电脑上的 DeskPane，并在“本机被控”里设置“系统共享”",
    "此主機僅允許終端機連線。請更新對方電腦上的 DeskPane，並在「本機受控」裡設定「系統分享」");
message!(control_busy,
    "Another device has control",
    "其他设备正在控制",
    "其他裝置正在控制");
message!(single_window_unsupported,
    "This Host cannot share a single window",
    "此主机不支持单窗口共享",
    "此主機不支援單一視窗分享");
message!(app_audio_unsupported,
    "This Host cannot share audio from a single app",
    "此主机不支持单独分享应用音频",
    "此主機不支援單獨分享應用程式音訊");
message!(revoked,
    "The Host unpaired this device",
    "主机已撤销配对",
    "主機已撤銷配對");
message!(input_unavailable,
    "Windows cannot send input to the current desktop",
    "Windows 无法向当前桌面发送输入",
    "Windows 無法向目前桌面傳送輸入");
message!(network_error,
    "Check the network and try again",
    "请检查网络后重试",
    "請檢查網路後重試");
message!(panel_closed,
    "The Host panel closed during startup",
    "主机面板在启动时已关闭",
    "主機面板在啟動時已關閉");
message!(process_exited,
    "Process exited",
    "进程已退出",
    "處理程序已結束");
message!(close,
    "Close",
    "关闭",
    "關閉");
message!(frame_details(width: Display, height: Display, format: Display, delay: Display),
    "{width}×{height} · {format} · Transfer {delay} µs",
    "{width}×{height} · {format} · 传递 {delay} µs",
    "{width}×{height} · {format} · 傳遞 {delay} µs");
message!(frame_stats(frame: Display, shown: Display, captured: Display, received: Display, displayed: Display, dropped: Display),
    "{frame} · {shown:.1}/{captured:.1} fps · Received {received} · Shown {displayed} · Dropped {dropped}",
    "{frame} · {shown:.1}/{captured:.1} fps · 收到 {received} · 显示 {displayed} · 丢帧 {dropped}",
    "{frame} · {shown:.1}/{captured:.1} fps · 收到 {received} · 顯示 {displayed} · 掉格 {dropped}");
message!(fingerprint_short,
    "Fingerprint",
    "证书指纹",
    "憑證指紋");

message!(network_video_required,
    "Pair again with the short number and a code to use network video",
    "请用短号和码重新配对以使用网络视频",
    "請使用短號和碼重新配對以使用網路視訊");
message!(network_audio_required,
    "Pair again with the short number and a code to use network audio",
    "请用短号和码重新配对以使用网络音频",
    "請使用短號和碼重新配對以使用網路音訊");
message!(portal_video,
    "Allow screen sharing for this device on the KDE desktop",
    "请在 KDE 桌面允许向此设备共享屏幕",
    "請在 KDE 桌面允許與此裝置分享螢幕");
message!(portal_audio,
    "Allow audio sharing separately on the Linux Host",
    "请在 Linux 主机上单独允许音频共享",
    "請在 Linux 主機上另外允許分享音訊");
message!(video_unavailable_host,
    "This Host cannot stream video",
    "此主机不支持网络视频",
    "此主機不支援網路視訊");

// Earlier versions persisted these two literal values instead of mode IDs.
// Recognize them only when rendering history, leaving the stored record intact.
pub fn history_mode(value: &str) -> &str {
    current().history_mode(value)
}

impl Language {
    fn history_mode(self, value: &str) -> &str {
        match value {
            "control" | "键鼠控制" => self.input_control(),
            "view_only" | "仅观看" => self.view_only(),
            _ => value,
        }
    }
}

#[test]
fn history_recognizes_legacy_modes_in_each_language() {
    for language in [Language::English, Language::Simplified, Language::Traditional] {
        for value in ["control", "键鼠控制"] {
            assert_eq!(language.history_mode(value), language.input_control());
        }
        for value in ["view_only", "仅观看"] {
            assert_eq!(language.history_mode(value), language.view_only());
        }
        assert_eq!(language.history_mode("未知模式"), "未知模式");
    }
}

message!(menu_about,
    "About DeskPane…",
    "关于 DeskPane…",
    "關於 DeskPane…");
message!(menu_settings,
    "Settings…",
    "设置…",
    "設定…");
message!(menu_hide,
    "Hide DeskPane",
    "隐藏 DeskPane",
    "隱藏 DeskPane");
message!(menu_hide_others,
    "Hide Others",
    "隐藏其他应用",
    "隱藏其他程式");
message!(menu_show_all,
    "Show All",
    "显示全部",
    "顯示全部");
message!(menu_edit,
    "Edit",
    "编辑",
    "編輯");
message!(menu_undo,
    "Undo",
    "撤销",
    "還原");
message!(menu_redo,
    "Redo",
    "重做",
    "重做");
message!(menu_cut,
    "Cut",
    "剪切",
    "剪下");
message!(menu_select_all,
    "Select All",
    "全选",
    "全選");
message!(menu_window,
    "Window",
    "窗口",
    "視窗");
message!(menu_minimize,
    "Minimize",
    "最小化",
    "縮到最小");
message!(menu_zoom,
    "Zoom",
    "缩放",
    "縮放");
message!(show_main_window,
    "Show Main Window",
    "显示主窗口",
    "顯示主視窗");
message!(development_build,
    "Development build",
    "开发版本",
    "開發版本");
message!(app_settings,
    "Settings",
    "设置",
    "設定");
message!(development_committed(time: Display),
    "Development build · committed {time}",
    "开发版本 · 提交于 {time}",
    "開發版本 · 提交於 {time}");
message!(development_modified(time: Display),
    "Development build · committed {time} · with uncommitted changes",
    "开发版本 · 提交于 {time} · 有未提交的修改",
    "開發版本 · 提交於 {time} · 有未提交的修改");
message!(released_at(time: Display),
    "Released {time}",
    "发布于 {time}",
    "發布於 {time}");
message!(date_time(year: Display, month: Display, day: Display, time: Display),
    "{month} {day}, {year}, {time}",
    "{year}年{month}月{day}日 {time}",
    "{year}年{month}月{day}日 {time}");
message!(copy_version,
    "Copy version",
    "复制版本信息",
    "複製版本資訊");
message!(about_deskpane,
    "About DeskPane",
    "关于 DeskPane",
    "關於 DeskPane");
message!(app_version(version: Display),
    "Version {version}",
    "版本 {version}",
    "版本 {version}");
message!(host_update_title,
    "Host software",
    "主机程序",
    "主機程式");
message!(host_update_version(version: Display),
    "Installed on Host  ·  {version}",
    "主机当前版本  ·  {version}",
    "主機目前版本  ·  {version}");
message!(host_update_now,
    "Update Host",
    "升级主机",
    "升級主機");
message!(host_update_control,
    "Connect and take control of this desktop to update the Host.",
    "请连接并控制此桌面，再升级主机。",
    "請連線並控制此桌面，再升級主機。");
message!(host_update_old,
    "This Host does not support remote updates. Update it locally first.",
    "此主机不支持远程升级，请先在主机上手动更新。",
    "此主機不支援遠端升級，請先在主機上手動更新。");
message!(host_update_permission,
    "The Host cannot replace this installation with its current permissions. Update it locally.",
    "主机当前权限不足，无法替换此安装，请在主机上手动更新。",
    "主機目前權限不足，無法取代此安裝，請在主機上手動更新。");
message!(host_update_busy,
    "Another update is in progress. Try again later.",
    "正在进行另一项更新，请稍后重试。",
    "正在進行另一項更新，請稍後再試。");
message!(host_update_package,
    "The downloaded Host package failed verification.",
    "主机安装包未通过验证。",
    "主機安裝套件未通過驗證。");
message!(host_update_failed,
    "The Host could not complete the installation. Check the service and running applications on the Host.",
    "主机无法完成安装，请检查主机上的服务和正在运行的程序。",
    "主機無法完成安裝，請檢查主機上的服務和正在執行的程式。");
message!(host_update_interrupts,
    "Restarting DeskPane on the Host will interrupt its sessions and terminals.",
    "重启主机上的 DeskPane 会中断该主机上的会话和终端。",
    "重新啟動主機上的 DeskPane 會中斷該主機上的工作階段和終端機。");
message!(host_update_restart(version: Display),
    "Restarting DeskPane on the Host. Reconnecting to verify {version}…",
    "主机上的 DeskPane 正在重启，将自动重连并核实版本 {version}…",
    "主機上的 DeskPane 正在重新啟動，將自動重新連線並核實版本 {version}…");
message!(host_update_unverified,
    "Could not verify the new Host version. Reconnect to check.",
    "未能核实主机的新版本，请重新连接查看。",
    "未能核實主機的新版本，請重新連線查看。");
message!(host_update_mismatch(version: Display),
    "The Host reconnected without the expected version {version}. The update may have rolled back.",
    "重连后主机版本与预期的 {version} 不符，升级可能已回退。",
    "重新連線後主機版本與預期的 {version} 不符，升級可能已還原。");
message!(host_update_offline,
    "Connection lost during the update. Reconnect and check the Host version.",
    "更新期间连接中断，请重连并检查主机版本。",
    "更新期間連線中斷，請重新連線並檢查主機版本。");
message!(check_for_updates,
    "Check for updates",
    "检查更新",
    "檢查更新");
message!(checking_for_updates,
    "Checking…",
    "正在检查…",
    "正在檢查…");
message!(updates_up_to_date,
    "DeskPane is up to date",
    "DeskPane 已是最新版本",
    "DeskPane 已是最新版本");
message!(update_available(version: Display),
    "DeskPane {version} is available",
    "有新版本 DeskPane {version}",
    "有新版本 DeskPane {version}");
message!(update_badge,
    "Update",
    "有更新",
    "有更新");
message!(automatic_update_check,
    "Check for updates automatically",
    "自动检查更新",
    "自動檢查更新");
message!(automatic_update_check_hint,
    "Asks GitHub for the latest version at launch and about once a day. Nothing is downloaded or installed without a click.",
    "启动时和之后大约每天向 GitHub 查询一次最新版本。不点击就不会下载或安装。",
    "啟動時和之後大約每天向 GitHub 查詢一次最新版本。不點擊就不會下載或安裝。");
message!(update_and_restart,
    "Update and restart",
    "更新并重启",
    "更新並重新啟動");
message!(update_trust_hint,
    "The download is checked against the checksum of the same release. That shows it is complete and unchanged, not who built it.",
    "下载后会核对同一发布页的校验值。这能确认文件完整、没有变动，但不能证明是谁构建的。",
    "下載後會核對同一發布頁的校驗值。這能確認檔案完整、沒有變動，但不能證明是誰建置的。");
message!(update_permissions_hint,
    "macOS may ask for camera, microphone and local network access again after the update.",
    "更新后 macOS 可能会再次询问摄像头、麦克风和本地网络权限。",
    "更新後 macOS 可能會再次詢問攝影機、麥克風和區域網路權限。");
message!(update_downloading(version: Display),
    "Downloading DeskPane {version}",
    "正在下载 DeskPane {version}",
    "正在下載 DeskPane {version}");
message!(update_progress(done: Display, total: Display),
    "{done} of {total} MB",
    "{done} / {total} MB",
    "{done} / {total} MB");
message!(update_verifying(version: Display),
    "Checking DeskPane {version}…",
    "正在校验 DeskPane {version}…",
    "正在驗證 DeskPane {version}…");
message!(update_installing(version: Display),
    "Installing DeskPane {version}. It restarts by itself…",
    "正在安装 DeskPane {version}，完成后会自动重启…",
    "正在安裝 DeskPane {version}，完成後會自動重新啟動…");
message!(update_ready(version: Display),
    "DeskPane {version} is ready to install",
    "DeskPane {version} 已准备好安装",
    "DeskPane {version} 已準備好安裝");
message!(update_interrupts,
    "A session, terminal, pairing or visitor is active. Restarting ends it.",
    "当前有会话、终端、配对或访问者正在使用，重启会中断它们。",
    "目前有工作階段、終端機、配對或訪客正在使用，重新啟動會中斷它們。");
message!(update_interrupt_now,
    "End them and restart",
    "中断并重启",
    "中斷並重新啟動");
message!(update_later,
    "Later",
    "稍后",
    "稍後");
message!(updated_to(version: Display),
    "Updated to {version}",
    "已更新到 {version}",
    "已更新到 {version}");
message!(update_install_failed(version: Display),
    "DeskPane {version} was not installed. This version keeps working",
    "DeskPane {version} 没有安装成功，当前版本可以继续使用",
    "DeskPane {version} 沒有安裝成功，目前版本可以繼續使用");
message!(update_network,
    "GitHub could not be reached. Check the network and try again.",
    "无法连接 GitHub，请检查网络后重试。",
    "無法連線到 GitHub，請檢查網路後重試。");
message!(update_rate_limited,
    "GitHub is limiting requests from this network. Try again later.",
    "GitHub 限制了当前网络的请求次数，请稍后再试。",
    "GitHub 限制了目前網路的要求次數，請稍後再試。");
message!(update_rate_limited_until(time: Display),
    "GitHub is limiting requests from this network until {time}.",
    "GitHub 限制了当前网络的请求次数，{time} 后可以再试。",
    "GitHub 限制了目前網路的要求次數，{time} 後可以再試。");
message!(update_list_unusable,
    "GitHub’s answer contained no usable release.",
    "GitHub 返回的内容里没有可用的版本。",
    "GitHub 傳回的內容裡沒有可用的版本。");
message!(update_no_package,
    "This release has no package for this system.",
    "该版本没有适用于此系统的安装包。",
    "該版本沒有適用於此系統的安裝套件。");
message!(update_checksum,
    "The download does not match its published checksum and was deleted.",
    "下载的文件与公布的校验值不一致，已删除。",
    "下載的檔案與公布的校驗值不一致，已刪除。");
message!(update_package(detail: Display),
    "The package is not the expected DeskPane version ({detail}).",
    "安装包不是预期的 DeskPane 版本（{detail}）。",
    "安裝套件不是預期的 DeskPane 版本（{detail}）。");
message!(update_not_installed,
    "This copy was not started from a release package, so it cannot replace itself.",
    "当前程序不是从发布包启动的，无法自动替换。",
    "目前程式不是從發布套件啟動的，無法自動取代。");
message!(update_translocated,
    "macOS is running DeskPane from a temporary location. Move it to Applications in Finder, open it again and then update.",
    "macOS 正在从临时位置运行 DeskPane。请在访达里把它移到“应用程序”，重新打开后再更新。",
    "macOS 正在從暫時位置執行 DeskPane。請在 Finder 裡把它移到「應用程式」，重新打開後再更新。");
message!(update_read_only(path: Display),
    "DeskPane may not change {path}. Download the new version and replace it by hand.",
    "DeskPane 没有权限修改 {path}，请下载新版本后手动替换。",
    "DeskPane 沒有權限修改 {path}，請下載新版本後手動取代。");
message!(update_disk_full,
    "There is not enough free disk space.",
    "磁盘空间不足。",
    "磁碟空間不足。");
message!(update_rolled_back,
    "The new version did not start, so the previous one was put back.",
    "新版本没有正常启动，已恢复原来的版本。",
    "新版本沒有正常啟動，已還原原來的版本。");
message!(update_other(detail: Display),
    "The system reported: {detail}",
    "系统报告：{detail}",
    "系統回報：{detail}");
message!(open_release_page,
    "Open release page",
    "前往发布页面",
    "前往發布頁面");
message!(update_check_failed,
    "Couldn’t check for updates",
    "无法检查更新",
    "無法檢查更新");
message!(retry_update_check,
    "Retry",
    "重试",
    "重試");
message!(language_applied,
    "Saved",
    "已保存",
    "已儲存");
// Virtual display: session diagnostics sent by the Host.
message!(vd_driver_missing,
    "The virtual display driver is not installed on the Host. Install it under Remote access on that computer.",
    "主机尚未安装虚拟副屏驱动。请在那台电脑的“本机被控”中安装。",
    "主機尚未安裝虛擬副螢幕驅動程式。請在那台電腦的「本機受控」中安裝。");
message!(vd_driver_foreign,
    "Another app on the Host set up the virtual display driver. To use it, choose “Use the installed driver” under Remote access on the Host.",
    "主机上的其他程序已安装虚拟副屏驱动。如需使用，请在主机的“本机被控”中选择“使用已安装的驱动”。",
    "主機上的其他程式已安裝虛擬副螢幕驅動程式。如需使用，請在主機的「本機受控」中選擇「使用已安裝的驅動程式」。");
message!(vd_driver_broken,
    "The virtual display driver on the Host reports a problem. Install it again on that computer.",
    "主机上的虚拟副屏驱动有问题，请在那台电脑上重新安装。",
    "主機上的虛擬副螢幕驅動程式發生問題，請在那台電腦上重新安裝。");
message!(vd_service_required,
    "Virtual displays need DeskPane installed as a system service on the Host.",
    "虚拟副屏需要主机将 DeskPane 安装为系统服务。",
    "虛擬副螢幕需要主機將 DeskPane 安裝為系統服務。");
message!(vd_controller_only,
    "Only the visitor with keyboard and mouse control can change the virtual display.",
    "只有拥有键鼠控制的访问者才能更改虚拟副屏。",
    "只有擁有鍵盤與滑鼠控制的訪客才能變更虛擬副螢幕。");
message!(vd_mode_unsupported,
    "The virtual display on the Host does not offer this resolution and refresh rate. Nothing was substituted.",
    "主机的虚拟副屏不支持此分辨率和刷新率，未改用其他模式。",
    "主機的虛擬副螢幕不支援此解析度與更新率。");
message!(vd_mode_failed,
    "Windows did not apply this resolution and refresh rate.",
    "Windows 未能应用此分辨率和刷新率。",
    "Windows 未能套用此解析度與更新率。");
message!(vd_mirror_unavailable,
    "Windows could not mirror the main display without changing it, so the virtual display extends the desktop instead.",
    "Windows 无法在不改动主屏的情况下复制主屏，虚拟副屏已改为扩展桌面。",
    "Windows 無法在不變更主螢幕的情況下複製主螢幕，虛擬副螢幕已改為延伸桌面。");
message!(vd_restore_failed,
    "Mirroring changed another display and Windows did not restore it completely. Check the display settings on the Host. The virtual display extends the desktop.",
    "复制时其他屏幕的设置被改动，Windows 未能完全恢复。请检查主机的显示设置。虚拟副屏已改为扩展桌面。",
    "複製時其他螢幕的設定遭到變更，Windows 未能完全恢復。請檢查主機的顯示設定。虛擬副螢幕已改為延伸桌面。");
message!(vd_timeout,
    "The virtual display did not appear in time.",
    "虚拟副屏未能及时出现。",
    "虛擬副螢幕未能及時出現。");
message!(vd_detached,
    "Windows took the virtual display off the desktop. It stays added and shows again when Windows puts it back.",
    "Windows 已将虚拟副屏从桌面撤下。副屏仍保留，Windows 重新显示时即恢复。",
    "Windows 已將虛擬副螢幕從桌面撤下。副螢幕仍保留，Windows 重新顯示時即恢復。");
message!(vd_in_use,
    "The virtual display adapter was turned on outside DeskPane, so DeskPane does not use it.",
    "虚拟副屏适配器已在 DeskPane 之外被启用，DeskPane 不会使用它。",
    "虛擬副螢幕介面卡已在 DeskPane 之外啟用，DeskPane 不會使用它。");
message!(vd_busy,
    "Several display changes are still waiting. Try again in a moment.",
    "还有多项副屏更改在等待处理，请稍后再试。",
    "還有多項副螢幕變更在等待處理，請稍後再試。");
message!(vd_cleanup_pending,
    "The virtual display could not be removed yet. DeskPane keeps trying, or remove it again.",
    "副屏暂时无法移除。DeskPane 会继续重试，你也可以再次移除。",
    "副螢幕暫時無法移除。DeskPane 會繼續重試，你也可以再次移除。");
message!(vd_only_display,
    "This is the only display of the host, so it was not removed: the host would show nothing. Connect a monitor to the host first, or disconnect: the display is then removed.",
    "这是主机唯一的显示器，移除后主机将没有任何画面，因此未移除。请先为主机接上显示器，或断开连接：副屏随后会自动移除。",
    "這是主機唯一的顯示器，移除後主機將沒有任何畫面，因此未移除。請先為主機接上顯示器，或中斷連線：副螢幕隨後會自動移除。");
message!(vd_no_display,
    "The Host has no display.",
    "主机没有显示器。",
    "主機沒有顯示器。");
message!(vd_starting,
    "Starting a virtual display…",
    "正在启动虚拟副屏…",
    "正在啟動虛擬副螢幕…");
message!(vd_failed,
    "The virtual display could not be changed.",
    "无法更改虚拟副屏。",
    "無法變更虛擬副螢幕。");
// Virtual display: session controls.
message!(virtual_display,
    "Virtual display",
    "虚拟副屏",
    "虛擬副螢幕");
message!(vd_off,
    "Off",
    "未开启",
    "未開啟");
message!(vd_applying,
    "Applying…",
    "正在应用…",
    "正在套用…");
message!(vd_remove,
    "Remove",
    "移除",
    "移除");
message!(vd_apply,
    "Apply",
    "应用",
    "套用");
message!(vd_actual(width: Display, height: Display, hz: Display),
    "{width} × {height} · {hz} Hz refresh",
    "{width} × {height} · 刷新率 {hz} Hz",
    "{width} × {height} · 更新率 {hz} Hz");
message!(vd_modes_available(modes: Display),
    "Available: {modes}",
    "可用：{modes}",
    "可用：{modes}");
message!(vd_on_connect,
    "Enabled for the next connection",
    "已开启，下次连接时应用",
    "已開啟，下次連線時套用");
message!(vd_layout,
    "Display mode",
    "显示模式",
    "顯示模式");
message!(vd_layout_replace_only,
    "Turn off original display",
    "关闭原主屏",
    "關閉原主螢幕");
message!(vd_replace_only_hint,
    "Use the virtual display as the main display. Restore the original display when you disconnect.",
    "虚拟屏接替原主屏，断开后恢复原主屏。",
    "虛擬螢幕接替原主螢幕，中斷連線後恢復原主螢幕。");
message!(vd_mirror_hint,
    "Show the same picture on both displays. Windows may use a lower resolution or refresh rate.",
    "两块屏幕显示相同画面，分辨率或刷新率可能降低。",
    "兩個螢幕顯示相同畫面，解析度或更新率可能降低。");
message!(vd_extend_hint,
    "Add a separate desktop area without changing the main display.",
    "保留主屏，增加一块独立的桌面区域。",
    "保留主螢幕，新增獨立的桌面區域。");
message!(vd_layout_mirror,
    "Mirror",
    "复制",
    "複製");
message!(vd_layout_extend,
    "Extend",
    "扩展",
    "延伸");
message!(vd_enable,
    "Enable virtual display",
    "启用虚拟副屏",
    "啟用虛擬副螢幕");
message!(vd_resolution,
    "Resolution",
    "分辨率",
    "解析度");
message!(vd_refresh_rate,
    "Refresh rate (Hz)",
    "刷新率（Hz）",
    "更新率（Hz）");
message!(vd_replacing,
    "The original main display is temporarily turned off and will be restored on exit.",
    "原主屏已暂时关闭，退出时自动恢复。",
    "原主螢幕已暫時關閉，結束時自動恢復。");
message!(vd_replace_unavailable,
    "Windows could not replace the main display without affecting other displays. Nothing was changed.",
    "Windows 无法在不影响其他屏幕的情况下替代主屏，未做更改。",
    "Windows 無法在不影響其他螢幕的情況下取代主螢幕，未做變更。");
message!(vd_add_extend,
    "Add extended virtual display",
    "新增扩展虚拟屏",
    "新增延伸虛擬螢幕");
message!(vd_capacity_reached,
    "An extended virtual display is already active (driver limit: 1).",
    "已有一块扩展虚拟屏（驱动上限：1 块）。",
    "已有一個延伸虛擬螢幕（驅動程式上限：1 個）。");
message!(vd_apply_on_connect,
    "Applies automatically on connect once the Host has the driver and you have control.",
    "连接后在主机已安装驱动且你拥有控制权时自动应用。",
    "連線後在主機已安裝驅動程式且你擁有控制權時自動套用。");
message!(vd_mirroring(width: Display, height: Display),
    "Mirrors the main display at {width} × {height}.",
    "以 {width} × {height} 复制主屏。",
    "以 {width} × {height} 複製主螢幕。");
message!(vd_alone,
    "The Host has no other display, so there is nothing to mirror: the virtual display is used on its own.",
    "主机没有其他屏幕，无可复制：虚拟副屏单独使用。",
    "主機沒有其他螢幕，無可複製：虛擬副螢幕單獨使用。");
message!(vd_hz_hint,
    "Hz is the refresh rate of the display. The stream frame rate (fps) is separate and can be lower.",
    "Hz 是副屏的刷新率，串流帧率（fps）另行决定，可能更低。",
    "Hz 是副螢幕的更新率，串流影格率（fps）另行決定，可能較低。");
message!(vd_unavailable,
    "This Host does not offer virtual displays.",
    "此主机不提供虚拟副屏。",
    "此主機不提供虛擬副螢幕。");
message!(vd_controller_hint,
    "Take control to add a virtual display.",
    "取得键鼠控制后即可添加虚拟副屏。",
    "取得鍵盤與滑鼠控制後即可新增虛擬副螢幕。");
// Virtual display driver on this computer (Remote access).
message!(vd_driver_title,
    "Virtual display driver",
    "虚拟副屏驱动",
    "虛擬副螢幕驅動程式");
message!(vd_local_missing,
    "Not installed. With it, the visitor with control can add a dedicated display for their session.",
    "未安装。安装后，拥有键鼠控制的访问者可以为会话添加一块专用副屏。",
    "未安裝。安裝後，擁有鍵盤與滑鼠控制的訪客可以為工作階段新增一個專用副螢幕。");
message!(vd_local_installed,
    "Installed. A display is only added while a visitor uses it, and removed afterwards.",
    "已安装。仅在访问者使用时添加副屏，结束后自动移除。",
    "已安裝。僅在訪客使用時新增副螢幕，結束後自動移除。");
message!(vd_local_foreign,
    "Another app has set up this driver. DeskPane can add its own display with the driver as it is, using only the resolutions and refresh rates set up there. That app's displays and settings stay unchanged.",
    "其他程序已安装此驱动。DeskPane 可直接使用它添加自己的副屏，但只能用其中已设置的分辨率和刷新率，不会改动该程序的屏幕和设置。",
    "其他程式已安裝此驅動程式。DeskPane 可直接使用它新增自己的副螢幕，但只能用其中已設定的解析度與更新率，不會變更該程式的螢幕與設定。");
message!(vd_reuse,
    "Use the installed driver",
    "使用已安装的驱动",
    "使用已安裝的驅動程式");
message!(vd_reuse_title,
    "Use the installed driver?",
    "使用已安装的驱动？",
    "使用已安裝的驅動程式？");
message!(vd_reuse_detail,
    "DeskPane adds its own display adapter on the driver another app installed, after checking the driver's publisher. Windows asks for administrator approval. Nothing is downloaded, and the other app's displays and settings stay unchanged. Adding an adapter can briefly interrupt other remote desktop apps such as GameViewer.",
    "DeskPane 将校验驱动发布者，然后在其他程序已安装的驱动上添加自己的显示适配器。Windows 会请求管理员批准。不会下载任何内容，也不会改动该程序的屏幕和设置。新增适配器可能短暂中断 GameViewer 等其他远程桌面软件。",
    "DeskPane 將驗證驅動程式發布者，然後在其他程式已安裝的驅動程式上新增自己的顯示介面卡。Windows 會要求管理員核准。不會下載任何內容，也不會變更該程式的螢幕與設定。新增介面卡可能短暫中斷 GameViewer 等其他遠端桌面軟體。");
message!(vd_repair,
    "Repair",
    "修复",
    "修復");
message!(vd_repair_title,
    "Repair the display adapter record?",
    "修复显示适配器记录？",
    "修復顯示介面卡記錄？");
message!(vd_repair_detail,
    "Use this if virtual displays stopped working after DeskPane's service lost its records. DeskPane checks that exactly one adapter carries its mark and that its driver comes from the approved publisher, then records it again. Windows asks for administrator approval. Nothing is downloaded, and no device, driver or setting changes.",
    "如果 DeskPane 服务丢失记录后副屏无法使用，请使用此项。DeskPane 会确认只有一个适配器带有它的标记、其驱动来自认可的发布者，然后重新记录。Windows 会请求管理员批准。不会下载任何内容，也不会改动任何设备、驱动或设置。",
    "如果 DeskPane 服務遺失記錄後副螢幕無法使用，請使用此項。DeskPane 會確認只有一個介面卡帶有它的標記、其驅動程式來自認可的發布者，然後重新記錄。Windows 會要求管理員核准。不會下載任何內容，也不會變更任何裝置、驅動程式或設定。");
message!(vd_incompatible,
    "The driver another app installed cannot be shared: it is not from the approved publisher or is set up for several displays. DeskPane left it unchanged.",
    "其他程序安装的驱动无法共用：发布者未经核准，或已设置为多个屏幕。DeskPane 未作任何改动。",
    "其他程式安裝的驅動程式無法共用：發布者未經核准，或已設定為多個螢幕。DeskPane 未作任何變更。");
message!(vd_local_broken,
    "Installed, but Windows reports a problem. Install again to repair it.",
    "已安装，但 Windows 报告有问题。重新安装即可修复。",
    "已安裝，但 Windows 回報有問題。重新安裝即可修復。");
message!(vd_unsupported_arm64,
    "Virtual displays are not available on Windows on ARM yet. DeskPane does not download or install the driver here.",
    "ARM 版 Windows 暂不支持虚拟副屏，DeskPane 不会在此下载或安装驱动。",
    "ARM 版 Windows 暫不支援虛擬副螢幕，DeskPane 不會在此下載或安裝驅動程式。");
message!(vd_unsupported_architecture,
    "Virtual displays are only available on 64-bit Windows for x64 processors. DeskPane does not download or install the driver here.",
    "虚拟副屏仅支持 x64 处理器的 64 位 Windows，DeskPane 不会在此下载或安装驱动。",
    "虛擬副螢幕僅支援 x64 處理器的 64 位元 Windows，DeskPane 不會在此下載或安裝驅動程式。");
message!(vd_architecture_unknown,
    "DeskPane could not tell which processor this computer has, so it does not install the driver. Restart DeskPane and try again.",
    "DeskPane 无法确定这台电脑的处理器架构，因此不安装驱动。请重新启动 DeskPane 后再试。",
    "DeskPane 無法確定這台電腦的處理器架構，因此不安裝驅動程式。請重新啟動 DeskPane 後再試。");
message!(vd_local_service_first,
    "Install DeskPane as a system service first.",
    "请先将 DeskPane 安装为系统服务。",
    "請先將 DeskPane 安裝為系統服務。");
message!(vd_install,
    "Download and install",
    "下载并安装",
    "下載並安裝");
message!(vd_retry,
    "Try again",
    "重试",
    "重試");
message!(vd_install_title,
    "Install the virtual display driver?",
    "安装虚拟副屏驱动？",
    "安裝虛擬副螢幕驅動程式？");
message!(vd_install_detail(version: Display),
    "DeskPane downloads Virtual Display Driver {version} from its official release, checks the file and its publisher, then asks Windows to install it. Windows asks for administrator approval and may ask you to trust the publisher. Installing adds a display adapter, which can briefly interrupt other remote desktop apps such as GameViewer.",
    "DeskPane 将从官方发布页下载 Virtual Display Driver {version}，校验文件及发布者后交由 Windows 安装。Windows 会请求管理员批准，并可能询问是否信任发布者。安装会新增一个显示适配器，可能短暂中断 GameViewer 等其他远程桌面软件。",
    "DeskPane 將從官方發布頁下載 Virtual Display Driver {version}，驗證檔案及發布者後交由 Windows 安裝。Windows 會要求管理員核准，並可能詢問是否信任發布者。安裝會新增一個顯示介面卡，可能短暫中斷 GameViewer 等其他遠端桌面軟體。");
message!(vd_downloading(percent: Display),
    "Downloading… {percent}%",
    "正在下载… {percent}%",
    "正在下載… {percent}%");
message!(vd_waiting_windows,
    "Checking and waiting for Windows approval…",
    "正在校验并等待 Windows 批准…",
    "正在驗證並等待 Windows 核准…");
message!(vd_installed_now,
    "Installed.",
    "已安装。",
    "已安裝。");
message!(vd_restart_required,
    "Installed. Restart Windows to finish.",
    "已安装，重启 Windows 后完成。",
    "已安裝，重新啟動 Windows 後完成。");
message!(vd_cancelled,
    "Installation cancelled. Nothing was changed.",
    "已取消安装，未做任何更改。",
    "已取消安裝，未做任何變更。");
message!(vd_download_failed,
    "The download failed. Check the internet connection and try again.",
    "下载失败。请检查网络连接后重试。",
    "下載失敗。請檢查網路連線後重試。");
message!(vd_checksum_mismatch,
    "The download did not match the approved version and was discarded. Nothing was installed.",
    "下载内容与核准版本不符，已丢弃，未安装任何内容。",
    "下載內容與核准版本不符，已捨棄，未安裝任何內容。");
message!(vd_signature_invalid,
    "The driver's signature is not valid. Nothing was installed.",
    "驱动签名无效，未安装任何内容。",
    "驅動程式簽章無效，未安裝任何內容。");
message!(vd_unexpected_publisher,
    "The driver is not signed by the approved publisher. Nothing was installed.",
    "驱动并非由核准的发布者签名，未安装任何内容。",
    "驅動程式並非由核准的發布者簽署，未安裝任何內容。");
message!(vd_driver_rejected,
    "Windows did not install the driver. If you declined its prompt, try again.",
    "Windows 未安装该驱动。如果您拒绝了系统提示，可以重试。",
    "Windows 未安裝該驅動程式。如果您拒絕了系統提示，可以重試。");
message!(vd_device_failed,
    "Windows could not set up the display adapter. Nothing was left behind.",
    "Windows 无法设置显示适配器，未留下任何内容。",
    "Windows 無法設定顯示介面卡，未留下任何內容。");
message!(vd_install_failed,
    "The installation failed.",
    "安装失败。",
    "安裝失敗。");
message!(file_transfer_hint,
    "Send and receive files without opening the desktop",
    "无需进入桌面即可双向收发文件与文件夹",
    "無須開啟桌面即可雙向收發檔案與資料夾");
message!(file_transfer_window_title(host: Display),
    "File transfer · {host}",
    "文件传输 · {host}",
    "檔案傳輸 · {host}");
message!(pair_before_file_transfer,
    "Pair a device before transferring files.",
    "请先配对设备后再使用文件传输。",
    "請先配對裝置後再使用檔案傳輸。");
message!(ft_connecting,
    "Connecting to Host…",
    "正在连接主机…",
    "正在連線至主機…");
message!(ft_connected,
    "Connected",
    "已连接",
    "已連線");
message!(ft_disconnected,
    "Disconnected",
    "已断开",
    "已中斷");
message!(ft_permission_denied,
    "This Host still limits file transfer. Allow it for this device on the Host, or update DeskPane there.",
    "此主机仍限制文件传输。请在主机上允许此设备传输文件，或更新主机上的 DeskPane。",
    "此主機仍限制檔案傳輸。請在主機上允許此裝置傳輸檔案，或更新主機上的 DeskPane。");
message!(ft_host_unsupported,
    "This Host version does not support file transfer. Update DeskPane on the Host, then reconnect.",
    "此主机版本不支持文件传输。请更新主机上的 DeskPane，然后重新连接。",
    "此主機版本不支援檔案傳輸。請更新主機上的 DeskPane，然後重新連線。");
message!(ft_protocol_error,
    "The file transfer handshake failed because a message was invalid.",
    "文件传输握手失败，收到的消息无效。",
    "檔案傳輸交握失敗，收到的訊息無效。");
message!(ft_reconnect,
    "Reconnect",
    "重新连接",
    "重新連線");
message!(ft_refresh,
    "Refresh",
    "刷新",
    "重新整理");
message!(ft_parent_dir,
    "Up",
    "上级目录",
    "上層資料夾");
message!(ft_new_folder,
    "New folder",
    "新建文件夹",
    "新增資料夾");
message!(ft_send_files,
    "Send files…",
    "发送文件…",
    "傳送檔案…");
message!(ft_send_folder,
    "Send folder…",
    "发送文件夹…",
    "傳送資料夾…");
message!(ft_download_selected,
    "Download",
    "下载",
    "下載");
message!(ft_local_save_dir(path: Display),
    "Download to: {path}",
    "下载保存到：{path}",
    "下載儲存至：{path}");
message!(ft_choose_local_dir,
    "Change folder…",
    "更改目录…",
    "變更資料夾…");
message!(ft_conflict_policy,
    "Name conflict",
    "同名冲突",
    "同名衝突");
message!(ft_policy_ask,
    "Ask",
    "每次询问",
    "每次詢問");
message!(ft_policy_keep_both,
    "Keep both",
    "保留两者",
    "保留兩者");
message!(ft_policy_skip,
    "Skip",
    "跳过",
    "跳過");
message!(ft_policy_overwrite,
    "Overwrite",
    "覆盖",
    "覆寫");
message!(ft_conflict_prompt(path: Display),
    "Destination already has “{path}”. Choose how to proceed:",
    "目标位置已存在同名文件「{path}」，请选择处理方式：",
    "目標位置已存在同名檔案「{path}」，請選擇處理方式：");
message!(ft_apply_to_all,
    "Apply to all",
    "应用到全部",
    "套用至全部");
message!(ft_remote_files,
    "Remote files",
    "远端文件",
    "遠端檔案");
message!(ft_transfers,
    "Transfers",
    "传输队列",
    "傳輸佇列");
message!(ft_empty_dir,
    "This folder is empty.",
    "此目录为空。",
    "此資料夾為空。");
message!(ft_no_transfers,
    "No transfers yet. Send files or folders, or pick a remote item to download.",
    "暂无传输任务。可发送本地文件/文件夹，或选择远端项目下载。",
    "尚無傳輸任務。可傳送本機檔案/資料夾，或選擇遠端項目下載。");
message!(ft_direction_upload,
    "Upload",
    "上传",
    "上傳");
message!(ft_direction_download,
    "Download",
    "下载",
    "下載");
message!(ft_status_verifying,
    "SHA-256 verified",
    "SHA-256 校验通过",
    "SHA-256 驗證通過");
message!(ft_status_resuming,
    "Resuming…",
    "断点续传中…",
    "斷點續傳中…");
message!(ft_status_cancelled,
    "Cancelled",
    "已取消",
    "已取消");
message!(ft_status_failed(reason: Display),
    "Failed · {reason}",
    "失败 · {reason}",
    "失敗 · {reason}");
message!(ft_resume_transfer,
    "Resume",
    "继续传输",
    "繼續傳輸");
message!(ft_symlink_badge,
    "Link (skipped)",
    "链接（已跳过）",
    "連結（已略過）");
message!(ft_clipboard_banner(count: Display),
    "Remote copied {count} file(s) · Paste to save locally",
    "远端复制了 {count} 个文件 · 点击粘贴到本地剪贴板",
    "遠端複製了 {count} 個檔案 · 點擊貼上至本機剪貼簿");
message!(ft_clipboard_paste_now,
    "Fetch to clipboard",
    "拉取到剪贴板",
    "擷取至剪貼簿");
message!(ft_clipboard_send_local(count: Display),
    "Send {count} copied file(s) to Host",
    "发送剪贴板中的 {count} 个文件到主机",
    "傳送剪貼簿中的 {count} 個檔案至主機");
message!(ft_clipboard_failed,
    "Could not put the received files on the clipboard.",
    "无法将接收的文件放入剪贴板。",
    "無法將接收的檔案放入剪貼簿。");
message!(ft_clipboard_ended,
    "Copied files are no longer being transferred, because the clipboard changed or another session uses it. Copy them again.",
    "已停止传输复制的文件：剪贴板内容已变化，或正由另一个会话使用。请重新复制。",
    "已停止傳輸複製的檔案：剪貼簿內容已變更，或正由另一個工作階段使用。請重新複製。");
message!(ft_clipboard_ready,
    "Remote files fetched and ready to paste locally.",
    "远端文件已拉取并写入本地剪贴板，可直接粘贴。",
    "遠端檔案已擷取並寫入本機剪貼簿，可直接貼上。");
message!(ft_picker_select_files,
    "Select files to send",
    "选择要发送的文件",
    "選擇要傳送的檔案");
message!(ft_picker_select_folder,
    "Select folder to send",
    "选择要发送的文件夹",
    "選擇要傳送的資料夾");
message!(ft_picker_select_dest,
    "Select download destination folder",
    "选择下载保存目录",
    "選擇下載儲存資料夾");
message!(ft_drop_hint(host: Display),
    "Drop to choose a folder on {host}",
    "松开后选择「{host}」上的保存位置",
    "放開後選擇「{host}」上的儲存位置");
message!(ft_drop_no_host,
    "Connect to a device before dropping files here.",
    "请先连接设备，再将文件拖到这里。",
    "請先連線裝置，再將檔案拖到這裡。");
message!(ft_drop_choose(count: Display, dir: Display),
    "Save {count} dropped item(s) to {dir}? To use another folder, open it below first.",
    "将拖入的 {count} 个项目保存到 {dir}？如需更换位置，请先在下方打开目标文件夹。",
    "將拖入的 {count} 個項目儲存到 {dir}？如需更換位置，請先在下方開啟目標資料夾。");
message!(ft_drop_waiting(count: Display),
    "{count} dropped item(s) are waiting. Nothing is sent until file transfer connects and you choose a folder.",
    "拖入的 {count} 个项目正在等待。文件传输连接成功并由你选择文件夹后才会发送。",
    "拖入的 {count} 個項目正在等待。檔案傳輸連線成功並由你選擇資料夾後才會傳送。");
message!(ft_drop_send,
    "Save here",
    "保存到此处",
    "儲存到此處");
message!(ft_drop_list_hint,
    "Drop files here to send them.",
    "将文件拖到这里即可发送。",
    "將檔案拖到這裡即可傳送。");

message!(host_code,
    "Connect to this computer",
    "连接此电脑",
    "連線到此電腦");
message!(use_temporary,
    "Temporary",
    "临时",
    "臨時");
message!(use_pair,
    "Long-term pairing",
    "长期配对",
    "長期配對");
message!(make_code,
    "Create code",
    "生成码",
    "產生碼");
message!(replace_offer,
    "Creating a new code invalidates the previous one.",
    "生成新码后，上一个码将作废。",
    "產生新碼後，上一個碼將作廢。");
message!(temporary_hint,
    "One guest can use the desktop with no time limit. After 5 minutes disconnected they need a new code.",
    "仅限一位访客使用桌面，连上后不限时长，断开超过 5 分钟需要新码。",
    "僅限一位訪客使用桌面，連線後不限時間，中斷超過 5 分鐘需要新碼。");
message!(pair_hint_new,
    "One device can connect anytime until removed. Only pair a device you trust.",
    "只能配对一台设备，配对后可随时连接，直到移除。请只配对可信设备。",
    "只能配對一台裝置，配對後可隨時連線，直到移除。請只配對可信裝置。");
message!(visit_audio,
    "Allow the guest to hear this computer’s sound",
    "允许访客听到此电脑的声音",
    "允許訪客聽到此電腦的聲音");
message!(copy_link,
    "Copy link",
    "复制网址",
    "複製網址");
message!(copy_invite,
    "Copy number and code",
    "复制短号和码",
    "複製短號和碼");
message!(void_offer,
    "Invalidate",
    "作废",
    "作廢");
message!(offer_used(name: Display),
    "Used by {name}",
    "已被“{name}”使用",
    "已由「{name}」使用");
message!(offer_spent,
    "Already used",
    "已使用",
    "已使用");
message!(offer_expired,
    "Expired. Create another code to continue.",
    "已过期，请重新生成码。",
    "已過期，請重新產生碼。");
message!(offer_withdrawn,
    "Code invalidated",
    "码已作废",
    "碼已作廢");
message!(offer_exhausted,
    "Too many wrong attempts. Create another code.",
    "错误次数过多，码已作废，请重新生成。",
    "錯誤次數過多，碼已作廢，請重新產生。");
message!(offer_local,
    "Too many attempts from outside. Use this code on the local network.",
    "外网尝试过多，此码现在只能在局域网内使用。",
    "外網嘗試過多，此碼現在只能在區域網路內使用。");
message!(offer_guest,
    "A guest connected. The pairing code is no longer valid.",
    "有临时访客接入，长期配对码已作废。",
    "有臨時訪客連入，長期配對碼已作廢。");
message!(number_change,
    "Change number",
    "更换短号",
    "更換短號");
message!(number_confirm,
    "Change this computer’s short number?",
    "更换此电脑的短号？",
    "更換此電腦的短號？");
message!(number_effect,
    "The old number will stop working immediately. Give guests the new number. Paired devices can still connect.",
    "旧短号将立即失效，请将新短号发给访客。已配对设备仍可连接。",
    "舊短號將立即失效，請將新短號傳給訪客。已配對裝置仍可連線。");
message!(number_working,
    "Changing the short number…",
    "正在更换短号…",
    "正在更換短號…");
message!(number_done(number: Display),
    "The new short number is {number}.",
    "短号已更换为 {number}。",
    "短號已更換為 {number}。");
message!(number_limited(seconds: Display),
    "The number did not change. Try again in {seconds} seconds.",
    "更换过于频繁，短号未变，请在 {seconds} 秒后重试。",
    "更換過於頻繁，短號未變，請在 {seconds} 秒後重試。");
message!(number_failed,
    "The number did not change. Check your network and try again.",
    "短号未变，请检查网络后重试。",
    "短號未變，請檢查網路後重試。");
message!(number_unsure,
    "The change could not be confirmed. Check the current number before sharing.",
    "无法确认更换结果，请先核对当前短号再分享。",
    "無法確認更換結果，請先核對目前短號再分享。");
message!(number_wait,
    "Cannot reach the short number service yet. We’ll keep trying. On the same network, use the app with the code.",
    "暂时无法连接短号查询服务，正在自动重试。同一局域网内可用客户端和码连接。",
    "暫時無法連線到短號查詢服務，正在自動重試。同一區域網路內可用用戶端和碼連線。");
message!(number_stale,
    "The number and link may not work yet. Use the app on the same network or try again later.",
    "短号和网址可能暂时无法连接。可在同一局域网内使用客户端，或稍后重试。",
    "短號和網址可能暫時無法連線。可在同一區域網路內使用用戶端，或稍後重試。");
message!(number_off,
    "Relay is off. Numbers and links are unavailable. Use the app and code on the same network.",
    "中继已关闭，短号和网址不可用。可在同一局域网内用客户端和码连接。",
    "中繼已關閉，短號和網址無法使用。可在同一區域網路內用用戶端和碼連線。");
message!(number_directory_off,
    "Short numbers are off. Use the address and code in the app.",
    "短号查询已关闭。请在客户端输入地址和码。",
    "短號查詢已關閉。請在用戶端輸入位址和碼。");
message!(number_offline,
    "No network connection. Connect both devices to the same network to use the code in the app.",
    "未连接网络。两台设备连入同一局域网后，可用客户端和码连接。",
    "未連接網路。兩台裝置連入同一區域網路後，可用用戶端和碼連線。");
message!(choose_pair,
    "Select Long-term pairing to create a code.",
    "请选择“长期配对”生成码。",
    "請選擇「長期配對」產生碼。");
message!(number_local,
    "No short numbers or temporary visits. Enter the address and code in the app.",
    "短号和临时访问暂不可用。请在客户端输入地址和码。",
    "短號和臨時存取暫時無法使用。請在用戶端輸入位址和碼。");
message!(host_visits,
    "Temporary visits",
    "临时访问",
    "臨時存取");
message!(end_guest,
    "Disconnect guest",
    "断开访客",
    "中斷訪客連線");
message!(guest_in_use(time: Display),
    "Connected · {time}",
    "使用中 · {time}",
    "使用中 · {time}");
message!(guest_gap(time: Display),
    "Disconnected · can reconnect for {time}",
    "已断开，{time} 内可重连",
    "已中斷，{time} 內可重新連線");
message!(guest_idle,
    "Disconnected",
    "已断开",
    "已中斷");
message!(app_kind,
    "App",
    "应用",
    "應用程式");
message!(browser_kind,
    "Browser",
    "浏览器",
    "瀏覽器");
message!(remove_device(name: Display),
    "Remove “{name}”?",
    "移除“{name}”？",
    "移除「{name}」？");
message!(remove_effect,
    "Current connections end immediately. A new code will be needed to reconnect.",
    "正在进行的连接会立即断开，之后需要新的码。",
    "進行中的連線會立即中斷，之後需要新的碼。");
message!(remove_access,
    "Remove",
    "移除",
    "移除");

message!(offer_saving,
    "Invalidating the code. Waiting for the change to be saved…",
    "正在作废码，等待保存更改…",
    "正在作廢碼，等待儲存變更…");

message!(offer_retry,
    "The removal could not be saved. Check disk space and retry before restarting the Host.",
    "移除未能保存。请检查磁盘空间，在重启主机程序前重试。",
    "移除未能儲存。請檢查磁碟空間，在重新啟動主機程式前重試。");

message!(retry_offer,
    "Retry removal",
    "重试移除",
    "重試移除");

message!(number_idle,
    "No short number yet. Create a code to request one.",
    "尚未取得短号，生成码后会自动获取。",
    "尚未取得短號，產生碼後會自動取得。");

message!(number_fetching,
    "Getting a short number… You can use the app on the same network.",
    "正在获取短号… 同一局域网内可用客户端连接。",
    "正在取得短號… 同一區域網路內可用用戶端連線。");

message!(custom_relay_hint,
    "Public links are unavailable. Enter the number and code in the app.",
    "公共网址不可用。请在客户端输入短号和码。",
    "公開網址無法使用。請在用戶端輸入短號和碼。");

message!(number_daily(seconds: Display),
    "Daily number change limit reached. Try again in {seconds} seconds.",
    "今天更换短号的次数已达上限，请在 {seconds} 秒后重试。",
    "今天更換短號的次數已達上限，請在 {seconds} 秒後重試。");

message!(menu_changed,
    "The Host status changed. Reopen the menu and try again.",
    "主机状态已变化，请重新打开菜单再试。",
    "主機狀態已變更，請重新開啟選單再試。");

message!(next_offer,
    "Next code",
    "下一个码",
    "下一個碼");

message!(offer_sound,
    "Sound allowed",
    "允许声音",
    "允許聲音");

message!(offer_silent,
    "No sound",
    "不允许声音",
    "不允許聲音");

message!(next_audio,
    "Sound changes apply only to the next code.",
    "声音设置只对下一个码生效。",
    "聲音設定只對下一個碼生效。");

message!(offer_pending,
    "A code is being invalidated. Try again after it has been saved.",
    "正在作废码，请等保存完成后再试。",
    "正在作廢碼，請等儲存完成後再試。");

message!(tray_exit_pending,
    "The Host has not confirmed the operation. Quit anyway? The change might not take effect.",
    "主机尚未确认操作。仍要退出吗？更改可能不会生效。",
    "主機尚未確認操作。仍要結束嗎？變更可能不會生效。");

message!(number_network,
    "Waiting for the network. The short number will appear automatically once connected.",
    "正在等待网络。连接后会自动取得短号。",
    "正在等待網路。連線後會自動取得短號。");

message!(tray_exit_unknown,
    "DeskPane couldn't check whether anyone is still connected. Connections may stay open. Quit the tray anyway?",
    "无法确认是否还有人在连接。退出后连接可能仍会保持。仍要退出托盘吗？",
    "無法確認是否還有人連線。結束後連線可能仍會保持。仍要結束系統匣嗎？");

// Remote single-application diagnostics and UI strings.
message!(app_audio_shared_process,
    "Audio is muted because several windows share this process and cannot be isolated reliably",
    "多个窗口共享同一进程，无法可靠隔离声音，已保持静音",
    "多個視窗共用同一處理程序，無法可靠隔離聲音，已保持靜音");
message!(app_audio_service_mode,
    "Per-application audio isolation is unavailable in this Host mode; staying silent",
    "当前主机模式不支持单应用声音隔离，已保持静音",
    "目前主機模式不支援單應用程式聲音隔離，已保持靜音");
message!(app_window_elevated,
    "This window runs with elevated privileges and cannot be controlled safely",
    "此窗口以管理员权限运行，无法安全控制",
    "此視窗以系統管理員權限執行，無法安全控制");
message!(app_window_protected,
    "This window restricts capture and cannot be streamed",
    "此窗口禁止画面捕获，无法传输",
    "此視窗禁止畫面擷取，無法傳輸");
message!(app_window_closed,
    "The remote application window was closed",
    "远端应用窗口已关闭",
    "遠端應用程式視窗已關閉");
message!(app_window_minimized,
    "The remote window is minimized; restore it to resume capture and input",
    "远端窗口已最小化，恢复后可继续显示与输入",
    "遠端視窗已最小化，還原後可繼續顯示與輸入");
message!(app_window_unavailable,
    "The remote window is temporarily hidden or unavailable; waiting for it to become visible again",
    "远端窗口暂时隐藏或不可用，等待其重新可见后自动恢复",
    "遠端視窗暫時隱藏或不可用，等待其重新可見後自動恢復");
message!(app_window_occluded,
    "The target window is obscured by another window; click was paused to avoid leaking input",
    "目标窗口被其他窗口遮挡，已暂停点击以防止输入泄漏",
    "目標視窗被其他視窗遮蔽，已暫停點擊以防止輸入外洩");
message!(app_window_unfocused,
    "Focus moved to another window on the Host; keyboard input is paused until this app is focused",
    "主机焦点已移至其他窗口，重新聚焦此应用前已暂停键盘输入",
    "主機焦點已移至其他視窗，重新聚焦此應用程式前已暫停鍵盤輸入");
message!(app_capture_failed,
    "Single-window capture paused because the window could not be captured safely",
    "无法安全捕获该窗口，已暂停单窗画面（不会回退到整桌面）",
    "無法安全擷取該視窗，已暫停單窗畫面（不會退回整桌面）");
message!(app_launch_failed,
    "Could not start the authorized application on the Host",
    "无法在主机上启动该已授权应用",
    "無法在主機上啟動該已授權應用程式");
message!(app_launch_timeout,
    "The application started but did not open an attachable main window in time",
    "应用已启动，但未在规定时间内打开可接入的主窗口",
    "應用程式已啟動，但未在規定時間內開啟可接入的主視窗");
message!(app_not_found,
    "The requested application or window is no longer available on the Host",
    "请求的应用或窗口在主机上已不可用",
    "請求的應用程式或視窗在主機上已無法使用");
message!(app_quit_unconfirmed,
    "Quitting a remote application requires explicit confirmation",
    "退出远端应用需要明确确认",
    "結束遠端應用程式需要明確確認");
message!(app_service_user_required,
    "An interactive user must be signed in on the Host to launch or attach remote applications",
    "主机须有普通用户登录交互桌面，才能启动或接入远程应用",
    "主機須有一般使用者登入互動桌面，才能啟動或接入遠端應用程式");
message!(remote_app_hello_rejected,
    "The Host rejected the initial application request. Check that the Host supports remote applications, update it if needed, and try again.",
    "主机拒绝了最初的单应用请求。请确认主机支持远程应用，必要时更新主机后重试。",
    "主機拒絕了最初的單應用程式要求。請確認主機支援遠端應用程式，必要時更新主機後重試。");
message!(remote_app_input_backlog,
    "Disconnected because the local input queue filled up. Reattach to the remote application to continue.",
    "本地输入队列已满，连接已断开。请重新接入远程应用以继续。",
    "本機輸入佇列已滿，連線已中斷。請重新連接遠端應用程式以繼續。");
message!(remote_app_write_timeout,
    "Disconnected because the Host stopped accepting data. Reconnect to continue.",
    "主机未及时接收数据，连接已断开。请重新连接以继续。",
    "主機未及時接收資料，連線已中斷。請重新連線以繼續。");
message!(remote_app_epoch_required,
    "Upgrade the Host to verify remote application video before viewing or sending input.",
    "请升级主机，以便在查看远程应用或发送输入前验证视频画面。",
    "請升級主機，以便在檢視遠端應用程式或傳送輸入前驗證視訊畫面。");
message!(app_unsupported_host,
    "This Host does not support remote applications yet; upgrade the Host",
    "此主机暂不支持远程单应用，请升级主机",
    "此主機尚不支援遠端單應用程式，請升級主機");
message!(app_disabled_clipboard,
    "Clipboard sync is disabled in single-application sessions for isolation",
    "为隔离无关窗口内容，单应用会话已停用剪贴板同步",
    "為隔離無關視窗內容，單應用程式工作階段已停用剪貼簿同步");
message!(app_disabled_shortcuts,
    "The Windows key and system shortcuts for switching and closing windows are disabled",
    "已停用 Windows 键和用于切换或关闭窗口的系统快捷键",
    "已停用 Windows 鍵和用於切換或關閉視窗的系統快速鍵");
message!(app_disabled_gamepad,
    "Gamepad forwarding is disabled in single-application sessions",
    "单应用会话已停用游戏手柄转发",
    "單應用程式工作階段已停用遊戲手把轉發");
message!(app_disabled_virtual_display,
    "Virtual display controls are disabled in single-application sessions",
    "单应用会话已停用虚拟显示器控制",
    "單應用程式工作階段已停用虛擬顯示器控制");
message!(app_disabled_file_clipboard,
    "File clipboard sync is disabled in single-application sessions for isolation",
    "为隔离无关窗口内容，单应用会话已停用文件剪贴板同步",
    "為隔離無關視窗內容，單應用程式工作階段已停用檔案剪貼簿同步");
message!(remote_apps_title,
    "Remote Applications",
    "远程应用",
    "遠端應用程式");
message!(remote_apps_hint,
    "Launch an authorized app or attach an open window in its own Mac window",
    "启动已授权应用或接入运行中的窗口，在独立本地窗口中显示",
    "啟動已授權應用程式或接入執行中的視窗，在獨立本機視窗中顯示");
message!(remote_apps_refresh,
    "Refresh",
    "刷新",
    "重新整理");
message!(remote_apps_loading,
    "Loading apps and open windows…",
    "正在加载已授权应用与运行中窗口…",
    "正在載入已授權應用程式與執行中視窗…");
message!(remote_apps_favorites,
    "Favorites",
    "常用应用",
    "常用應用程式");
message!(remote_apps_authorized,
    "Authorized Applications",
    "可启动应用",
    "可啟動應用程式");
message!(remote_apps_running,
    "Open Windows",
    "运行中的窗口",
    "執行中的視窗");
message!(remote_apps_empty_catalog,
    "No launchable authorized applications reported by this Host",
    "主机未报告可启动的已授权应用",
    "主機未回報可啟動的已授權應用程式");
message!(remote_apps_empty_windows,
    "No attachable windows are open on this Host",
    "主机当前没有可接入的运行窗口",
    "主機目前沒有可接入的執行視窗");
message!(remote_app_launch,
    "Launch",
    "启动",
    "啟動");
message!(remote_app_attach,
    "Attach",
    "接入",
    "接入");
message!(remote_app_focus_window,
    "Focus",
    "切到窗口",
    "切換視窗");
message!(remote_app_favorite_add,
    "Pin to favorites",
    "加入常用",
    "加入常用");
message!(remote_app_favorite_remove,
    "Remove from favorites",
    "取消常用",
    "取消常用");
message!(remote_apps_launcher_title,
    "Launch Remote App",
    "启动远程应用",
    "啟動遠端應用程式");
message!(remote_apps_launcher_search_placeholder,
    "Search apps…",
    "搜索应用…",
    "搜尋應用程式…");
message!(remote_apps_search_empty,
    "No matching apps",
    "未找到匹配的应用",
    "找不到符合的應用程式");
message!(remote_app_launching,
    "Launching…",
    "启动中…",
    "啟動中…");
message!(remote_app_launch_failed_retry,
    "Failed · Retry",
    "启动失败 · 重试",
    "啟動失敗 · 重試");
message!(remote_app_unavailable,
    "Unavailable",
    "不可用",
    "無法使用");
message!(remote_app_restricted,
    "Restricted",
    "受限",
    "受限");
message!(remote_app_minimized_short,
    "Minimized",
    "已最小化",
    "已最小化");
message!(remote_app_open,
    "Open",
    "打开",
    "開啟");
message!(remote_app_retry,
    "Retry",
    "重试",
    "重試");
message!(remote_app_open_tile(name: Display),
    "Open {name}",
    "打开 {name}",
    "開啟 {name}");
message!(remote_app_launch_tile(name: Display),
    "Launch {name}",
    "启动 {name}",
    "啟動 {name}");
message!(remote_app_favorite_add_for(name: Display),
    "Pin {name} to favorites",
    "收藏 {name}",
    "收藏 {name}");
message!(remote_app_favorite_remove_for(name: Display),
    "Remove {name} from favorites",
    "取消收藏 {name}",
    "取消收藏 {name}");
message!(app_snapshot_busy,
    "App preview snapshots are busy; try again shortly",
    "应用预览快照正忙，请稍后重试",
    "應用程式預覽快照正忙，請稍後重試");
message!(remote_app_disconnect,
    "Disconnect",
    "断开连接",
    "中斷連線");
message!(remote_app_disconnect_hint,
    "Close this Mac window and keep the remote app running",
    "关闭此本地窗口，保留远端应用继续运行",
    "關閉此本機視窗，保留遠端應用程式繼續執行");
message!(remote_app_quit,
    "Quit App…",
    "退出远端应用…",
    "結束遠端應用程式…");
message!(remote_app_quit_waiting,
    "Waiting for the Host to confirm the quit request…",
    "正在等待主机确认退出请求…",
    "正在等候主機確認結束請求…");
message!(remote_app_quit_unknown,
    "Quit result unknown. You can disconnect and refresh the app list.\nIf the app is still running, attach to its window again.",
    "退出结果未知。可断开连接并刷新应用列表。\n若应用仍在运行，可重新接入其窗口。",
    "結束結果未知。可中斷連線並重新整理應用程式清單。\n若應用程式仍在執行，可重新連接其視窗。");
message!(remote_app_disconnect_during_quit,
    "Disconnecting does not cancel a quit request already sent.",
    "断开连接不会取消已发送的退出请求。",
    "中斷連線不會取消已送出的結束請求。");
message!(remote_app_quit_confirm_title(app: Display),
    "Quit {app} on the Host?",
    "确认退出主机上的 {app}？",
    "確認結束主機上的 {app}？");
message!(remote_app_quit_confirm_body,
    "DeskPane will ask the application to close normally so any save prompts remain visible. Closing this window instead keeps the remote app running.",
    "DeskPane 会请求远端应用正常关闭，以保留未保存提示。如果只是断开连接，请直接关闭此窗口以保留远端应用。",
    "DeskPane 會請求遠端應用程式正常關閉，以保留未儲存提示。如果只是中斷連線，請直接關閉此視窗以保留遠端應用程式。");
message!(remote_app_quit_confirm_action,
    "Quit Remote App",
    "确认退出应用",
    "確認結束應用程式");
message!(remote_app_restore,
    "Restore Window",
    "恢复窗口",
    "還原視窗");
message!(remote_app_takeover,
    "Take Over Control",
    "接管控制",
    "接管控制");
message!(remote_app_read_only,
    "Read-only",
    "只读",
    "唯讀");
message!(remote_app_isolated_notice,
    "Single-window isolation active: clipboard, gamepad, and virtual display are disabled.",
    "单窗隔离已启用：剪贴板、手柄与虚拟显示器已停用。",
    "單窗隔離已啟用：剪貼簿、手把與虛擬顯示器已停用。");
message!(remote_app_audio_isolated,
    "App audio",
    "应用音频",
    "應用程式音訊");
message!(remote_app_audio_unavailable,
    "Audio muted (unisolatable)",
    "音频已停用（无法隔离）",
    "音訊已停用（無法隔離）");
message!(remote_app_connecting(name: Display),
    "Opening {name}…",
    "正在打开 {name}…",
    "正在開啟 {name}…");
message!(remote_app_window_title(title: Display, host: Display),
    "{title} — {host}",
    "{title} — {host}",
    "{title} — {host}");
message!(remote_apps_search_placeholder,
    "Filter applications or windows…",
    "筛选应用或窗口…",
    "篩選應用程式或視窗…");

// Local MCP (AI Agent Access)
message!(mcp_section_title,
    "Local MCP (AI Agent Access)",
    "本地 MCP（AI Agent 访问）",
    "本機 MCP（AI Agent 存取）");
message!(mcp_enable_label,
    "Enable local MCP service",
    "启用本地 MCP 服务",
    "啟用本機 MCP 服務");
message!(mcp_enable_hint,
    "Off by default. Accepts local agents only over a private socket, opens no network port, and requires explicit per-agent, per-host, per-session, and per-action grants.",
    "默认关闭。仅通过本机私有套接字接受本地 Agent，不开启网络端口，并按 Agent、主机、会话和动作独立授权。",
    "預設關閉。僅透過本機私有 Socket 接受本機 Agent，不開啟網路埠，並依 Agent、主機、工作階段與動作獨立授權。");
message!(mcp_stop_all,
    "Stop all agents",
    "一键停止全部 Agent",
    "一鍵停止全部 Agent");
message!(mcp_emergency_stopped,
    "All agent activity is stopped. Turn local MCP back on to allow new calls.",
    "已停止全部 Agent 活动。重新开启本地 MCP 后才会允许新的调用。",
    "已停止全部 Agent 活動。重新開啟本機 MCP 後才會允許新的呼叫。");
message!(mcp_status_listening(path: Display),
    "Listening locally at {path}",
    "正在本机监听：{path}",
    "正在本機監聽：{path}");
message!(mcp_status_off,
    "Local MCP is turned off. All agent calls are refused.",
    "本地 MCP 已关闭，所有 Agent 调用都会被拒绝。",
    "本機 MCP 已關閉，所有 Agent 呼叫都會被拒絕。");
message!(mcp_activity_summary(agents: Display, ops: Display),
    "Connected agents: {agents} · Active operations: {ops}",
    "已连接 Agent：{agents} · 在途操作：{ops}",
    "已連線 Agent：{agents} · 進行中操作：{ops}");
message!(mcp_agents_heading,
    "Authorized agents",
    "已登记 Agent",
    "已登記 Agent");
message!(mcp_agent_placeholder,
    "Agent ID (for example: local-agent)",
    "Agent ID（例如：local-agent）",
    "Agent ID（例如：local-agent）");
message!(mcp_add_agent,
    "Add agent",
    "添加 Agent",
    "新增 Agent");
message!(mcp_no_agents,
    "No agents registered yet. Unregistered agents are denied by default.",
    "尚未添加任何 Agent。未登记的 Agent 默认全部拒绝。",
    "尚未新增任何 Agent。未登記的 Agent 預設一律拒絕。");
message!(mcp_revoke,
    "Revoke",
    "撤销",
    "撤銷");
message!(mcp_grants_heading,
    "Permissions (default deny)",
    "细粒度授权（默认拒绝）",
    "細粒度授權（預設拒絕）");
message!(mcp_no_paired_hosts,
    "Pair a Host first before granting agent permissions.",
    "请先配对一台主机，再为 Agent 授予权限。",
    "請先配對一台主機，再為 Agent 授予權限。");
message!(mcp_host_queries_label,
    "Host queries and opening terminals",
    "主机查询与打开独立终端",
    "主機查詢與開啟獨立終端機");
message!(mcp_session_grants_label,
    "Per-session terminal permissions",
    "按终端会话独立授权",
    "依終端機工作階段獨立授權");
message!(mcp_no_terminal_sessions,
    "No open terminal sessions on this Host yet.",
    "此主机当前没有已打开的终端会话。",
    "此主機目前沒有已開啟的終端機工作階段。");
message!(mcp_scope_separation_note,
    "Query, terminal, single-application, and full-desktop permissions are completely separate and never auto-expand. Remote single-application actions (P4) wait on single-app client integration and never fall back to full desktop.",
    "查询、终端、单应用与整桌面控制权限完全独立，绝不自动扩大范围。远程单应用动作（P4）等待单应用客户端接口就绪，且绝不回退到整桌面。",
    "查詢、終端機、單一應用程式與整桌面控制權限完全獨立，絕不自動擴大範圍。遠端單一應用程式動作（P4）等待單一應用程式用戶端介面就緒，且絕不退回整桌面。");
message!(mcp_audit_heading,
    "Recent audit log (redacted)",
    "最近审计记录（已脱敏）",
    "最近稽核紀錄（已去識別化）");
message!(mcp_no_audit_entries,
    "No local MCP events recorded yet.",
    "尚无本地 MCP 审计记录。",
    "尚無本機 MCP 稽核紀錄。");
message!(mcp_sidebar_active(ops: Display),
    "MCP active · {ops} running",
    "MCP 已启用 · {ops} 个在途",
    "MCP 已啟用 · {ops} 個進行中");
message!(mcp_action_failed,
    "Could not update local MCP settings.",
    "未能更新本地 MCP 设置。",
    "無法更新本機 MCP 設定。");
message!(mcp_policy_waiting,
    "Waiting for another DeskPane instance to release MCP settings.",
    "正在等待另一个 DeskPane 实例释放 MCP 设置。",
    "正在等候另一個 DeskPane 執行個體釋放 MCP 設定。");
message!(mcp_policy_read_failed,
    "MCP is off. Could not lock or read mcp_policy.json. Check profile access and restart DeskPane.",
    "MCP 已关闭。无法锁定或读取 mcp_policy.json。请检查配置目录权限并重启 DeskPane。",
    "MCP 已關閉。無法鎖定或讀取 mcp_policy.json。請檢查設定目錄權限並重新啟動 DeskPane。");
message!(mcp_policy_invalid,
    "MCP is off. Check the format of mcp_policy.json and restart DeskPane. The file was left unchanged.",
    "MCP 已关闭。请检查 mcp_policy.json 的格式并重启 DeskPane。原文件未改动。",
    "MCP 已關閉。請檢查 mcp_policy.json 的格式並重新啟動 DeskPane。原始檔案未變更。");
message!(mcp_policy_save_failed,
    "Could not save MCP permissions. Revoked access remains blocked. Check profile storage before restarting.",
    "无法保存 MCP 权限。已撤销的访问仍被阻止。请在重启前检查配置目录的存储状态。",
    "無法儲存 MCP 權限。已撤銷的存取仍會被封鎖。請在重新啟動前檢查設定目錄的儲存狀態。");
message!(mcp_unsupported_platform,
    "Local MCP socket listener is currently available on macOS and Linux.",
    "本地 MCP 套接字监听目前仅在 macOS 和 Linux 上可用。",
    "本機 MCP Socket 監聽目前僅在 macOS 與 Linux 上可用。");
