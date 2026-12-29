// The page's own text. What a Host says is translated by the shared catalog in
// `host/crates/deskpane-i18n`. Terms follow docs/languages.md.

export const LANGUAGES = { en: 'English', 'zh-Hans': '简体中文', 'zh-Hant': '繁體中文' };

const TEXT = {
  language: ['Language', '语言', '語言'],
  follow_system: ['Follow system', '跟随系统', '跟隨系統'],
  loading: ['Starting…', '正在启动…', '正在啟動…'],
  e_link_load: ['The page could not start safely. Open the link again.', '页面无法安全启动，请重新打开网址。', '頁面無法安全啟動，請重新開啟網址。'],
  cancel: ['Cancel', '取消', '取消'],
  retry: ['Try again', '重试', '重試'],

  number: ['Short number', '短号', '短號'],
  code: ['Code', '码', '碼'],
  code_hint: [
    'Enter the six-character code on the Host. Uppercase and lowercase both work.',
    '输入主机上的 6 位码，不分大小写。',
    '輸入主機上的 6 位碼，不分大小寫。'],
  browser: ['Browser', '浏览器', '瀏覽器'],
  host_more: ['More options for {name}', '“{name}”的更多选项', '「{name}」的更多選項'],
  legacy: ['Use a legacy session key', '使用旧版会话密钥', '使用舊版工作階段金鑰'],
  choose_visit: ['Choose a visit', '选择访问', '選擇存取'],
  unfinished: ['Your last connection did not finish', '上次连接未完成', '上次連線未完成'],
  recover: ['Retry last connection', '重试上次连接', '重試上次連線'],
  retry_hint: ['Enter the code you used last time.', '请输入上次使用的码。', '請輸入上次使用的碼。'],
  disconnected: ['Disconnected from {name}', '已断开“{name}”', '已中斷與「{name}」的連線'],
  taken_over: ['A paired device took over this Host.', '已配对设备接管了此主机。', '已配對裝置接管了此主機。'],
  busy: ['Another device is using this Host.', '其他设备正在使用此主机。', '其他裝置正在使用此主機。'],
  remaining: [
    'When the desktop is free, reconnect within {time}. After that you need a new code.',
    '桌面空闲后，可在 {time} 内重新连接，之后需要新的码。',
    '桌面空閒後，可在 {time} 內重新連線，之後需要新的碼。'],
  reconnect_time: ['Reconnect within {time}. After that you need a new code.', '可在 {time} 内重新连接，之后需要新的码。', '可在 {time} 內重新連線，之後需要新的碼。'],
  ending: ['Ending visit…', '正在结束访问…', '正在結束存取…'],
  end_visit: ['End visit', '结束访问', '結束存取'],
  resume: ['Reconnect', '重新连接', '重新連線'],
  e_link: ['This link is incomplete or invalid. Copy it again from the Host.', '网址不完整或有误，请在主机上重新复制。', '網址不完整或有誤，請在主機上重新複製。'],
  e_number: ['Check the nine digits of the short number.', '短号有误，请检查 9 位数字。', '短號有誤，請檢查 9 位數字。'],
  e_misplaced: ['Enter the code in the next field and the short number here.', '这是码，请填在下一栏，这里填写短号。', '這是碼，請填在下一欄，這裡填寫短號。'],
  e_code_format: ['Enter the six letters and digits shown on the Host.', '请输入主机显示的 6 位字母和数字组合。', '請輸入主機顯示的 6 位英文字母和數字組合。'],
  e_digits: ['These six digits are for older apps. Create a new code on the Host.', '这是给旧版客户端用的数字码，请在主机上重新生成。', '這是給舊版用戶端用的數字碼，請在主機上重新產生。'],
  e_not_found: ['Short number not found. Check it on the Host.', '找不到此短号，请在主机上确认。', '找不到此短號，請在主機上確認。'],
  e_limited: ['Too many lookups.', '短号查询过于频繁。', '短號查詢過於頻繁。'],
  e_unavailable: ['The short number service is unavailable.', '短号查询服务暂时不可用。', '短號查詢服務暫時無法使用。'],
  lookup_wait: ['Try again in {time}.', '请在 {time} 后重试。', '請在 {time} 後重試。'],
  e_entry_refused: ['The Host declined the connection. Check its current short number and try again.', '主机拒绝了连接，请确认主机当前的短号后重试。', '主機拒絕了連線，請確認主機目前的短號後重試。'],
  e_exchange_busy: ['The Host is busy. Try again later.', '主机正忙，请稍后重试。', '主機正忙，請稍後重試。'],
  e_finish_busy: ['The guest list is full. End a visit on the Host and try again.', '访客已满，请在主机上结束一个访问后再试。', '訪客已滿，請在主機上結束一個存取後再試。'],
  e_finish_refused: ['The Host declined the visit. Check remote access and request a new code.', '主机拒绝了访问，请确认已开启本机被控并获取新码。', '主機拒絕了存取，請確認已啟用本機受控並取得新碼。'],
  e_wrong_code: ['The code is incorrect, expired or withdrawn. Check it or create another on the Host.', '码不正确、已过期或已撤销，请在主机上确认或重新生成。', '碼不正確、已過期或已撤銷，請在主機上確認或重新產生。'],
  hosts: ['My Hosts', '我的主机', '我的主機'],
  privacy: [
    'On a shared computer, use a temporary code and end your visit before leaving.',
    '公用电脑上请勿长期配对，离开前请结束访问。',
    '公用電腦上請勿長期配對，離開前請結束存取。'],
  iphone: ['On iPhone, add this site to your Home Screen.', '建议将此网站添加到 iPhone 主屏幕。', '建議將此網站加入 iPhone 主畫面。'],
  remembered: [
    'This browser remembers “{name}”. Clearing site data or closing a private window can erase the pairing.',
    '此浏览器已记住“{name}”。清除网站数据或关闭隐私窗口可能会丢失配对。',
    '此瀏覽器已記住「{name}」。清除網站資料或關閉私密視窗可能會遺失配對。'],
  dismiss: ['Got it', '知道了', '知道了'],
  unpair: ['Unpair', '取消配对', '取消配對'],
  unpairing: ['Unpairing…', '正在取消配对…', '正在取消配對…'],
  unpair_question: ['Unpair this browser from “{name}”? You will need a new code to connect.', '取消此浏览器与“{name}”的配对？之后需要新码才能连接。', '取消此瀏覽器與「{name}」的配對？之後需要新碼才能連線。'],
  e_unpaired: ['Pairing removed from this browser and the Host.', '已在此浏览器和主机两端取消配对。', '已在此瀏覽器和主機兩端取消配對。'],
  e_unpair_offline: ['Removed from this browser. The Host did not confirm removal. Check its device list and remove this browser there if it remains.', '此浏览器已取消配对，主机未确认移除。请检查主机设备列表，如仍有此浏览器，请将其移除。', '此瀏覽器已取消配對，主機未確認移除。請檢查主機裝置清單，如仍有此瀏覽器，請將其移除。'],
  e_unpair_storage: ['Could not clear the browser record. Allow site storage, retry and check the Host’s device list.', '无法清除此浏览器的配对记录，请允许网站存储后重试，并检查主机设备列表。', '無法清除此瀏覽器的配對記錄，請允許網站儲存資料後重試，並檢查主機裝置清單。'],
  take_over: ['Take over', '接管', '接管'],
  visitor: ['Guest', '访客', '訪客'],
  take_over_question: ['Guest “{guest}” is using “{name}”. Taking over will disconnect them.', '临时访客“{guest}”正在使用“{name}”。接管后，对方会断开。', '臨時訪客「{guest}」正在使用「{name}」。接管後，對方會中斷連線。'],
  move: ['Open in this tab', '在此标签页中打开', '在此分頁中開啟'],
  move_question: ['“{name}” is open in another tab. Disconnect that tab and open here?', '“{name}”已在其他标签页打开。断开那里的连接，在此打开？', '「{name}」已在其他分頁開啟。中斷該分頁的連線，在此開啟？'],
  e_move_timeout: ['The other tab did not respond. Disconnect it there and try again.', '其他标签页未响应。请在该页断开后重试。', '其他分頁未回應。請在該分頁中斷連線後重試。'],
  e_pair_moved: ['Opened in another tab. Continue there.', '已在其他标签页打开，请在那里继续。', '已在其他分頁開啟，請在該處繼續。'],
  e_pair_taken: ['A paired device took over this Host. Connect again when it disconnects.', '已配对设备接管了此主机，请在对方断开后重新连接。', '已配對裝置接管了此主機，請在對方中斷連線後重新連線。'],
  e_pair_disabled: [
    'Remote control is paused on the Host. Your pairing is still valid. Resume control on the Host, then reconnect.',
    '主机已暂停“本机被控”，配对仍然有效。请在主机上重新开启后再连接。',
    '主機已暫停「本機受控」，配對仍然有效。請在主機上重新開啟後再連線。'],
  e_control_disabled: [
    'Remote control is paused on the Host. Reconnect within the remaining time once it resumes. You may need a new code.',
    '主机已暂停“本机被控”。重新开启后请在剩余时间内重连，可能需要新码。',
    '主機已暫停「本機受控」。重新開啟後請在剩餘時間內重新連線，可能需要新碼。'],
  guest_restart: [
    'If the Host turned remote access off and back on, you may need a new code.',
    '如果主机关闭后又开启了“本机被控”，可能需要新码。',
    '如果主機關閉後又開啟了「本機受控」，可能需要新碼。'],
  e_pair_closing: [
    'The previous connection may still be closing, or the Host may be in use. Try again shortly.',
    '上次连接可能还在关闭，或主机正在使用。请稍后重试。',
    '上次連線可能還在關閉，或主機正在使用。請稍後再試。',
  ],
  e_pair_busy: ['Another device is using this Host. Try again when it disconnects.', '其他设备正在使用此主机，请在对方断开后重试。', '其他裝置正在使用此主機，請在對方中斷連線後重試。'],
  e_pair_prepare: [
    'Browser pairing storage failed before confirmation. The code was not used. Allow site storage, free space or leave private browsing, then try again.',
    '浏览器未能保存配对，尚未使用此码。请允许网站存储、释放空间或退出隐私浏览后重试。',
    '瀏覽器未能儲存配對，尚未使用此碼。請允許網站儲存資料、釋出空間或退出私密瀏覽後重試。'],
  e_pair_storage: [
    'Browser pairing storage is unavailable or full. Allow site storage, free space or leave private browsing, then retry the last connection if shown.',
    '浏览器无法保存或读取配对，可能空间已满。请允许网站存储、释放空间或退出隐私浏览。如有未完成的连接，请重试。',
    '瀏覽器無法儲存或讀取配對，可能空間已滿。請允許網站儲存資料、釋出空間或退出私密瀏覽。如有未完成的連線，請重試。'],
  e_pair_missing: ['The saved pairing is gone. Pair again and remove the old browser from the Host’s device list.', '已保存的配对已丢失。请重新配对，并在主机设备列表移除旧浏览器。', '已儲存的配對已遺失。請重新配對，並在主機裝置清單移除舊瀏覽器。'],
  e_pair_changed: ['The pairing changed in another tab. Check My Hosts before reconnecting.', '其他标签页已更改配对，请在“我的主机”中确认后重新连接。', '其他分頁已更改配對，請在「我的主機」中確認後重新連線。'],
  e_pair_removed: ['The Host no longer recognizes this browser. Pair again with a new code or unpair to remove the saved record.', '主机已不再认可此浏览器。请用新码重新配对，或取消配对以移除本地记录。', '主機已不再認可此瀏覽器。請用新碼重新配對，或取消配對以移除本機記錄。'],
  e_code_used: ['This code was already used. Create another on the Host.', '此码已被使用，请在主机上重新生成。', '此碼已被使用，請在主機上重新產生。'],
  e_used_retry: ['This code was used. Select Retry last connection or request a new code.', '此码已被使用，请选择“重试上次连接”或获取新码。', '此碼已被使用，請選擇「重試上次連線」或取得新碼。'],
  e_retry_unknown: ['Your last connection cannot be recovered. Enter the short number and code again.', '上次连接已无法恢复，请重新输入短号和码。', '上次連線已無法恢復，請重新輸入短號和碼。'],
  e_retry_code: ['Enter the previous code, or cancel and connect with a new code.', '请输入上次使用的码，或取消后用新码重新连接。', '請輸入上次使用的碼，或取消後用新碼重新連線。'],
  e_storage: ['This tab could not keep your visit. Allow site storage or try another browser.', '此标签页无法保存访问凭据，请允许网站存储或换用其他浏览器。', '此分頁無法儲存存取憑證，請允許網站儲存資料或改用其他瀏覽器。'],
  e_sharing_denied: [
    'The system declined desktop sharing. Open remote access on the Host, allow sharing in system settings and reconnect.',
    '系统拒绝了桌面共享。请在主机打开“本机被控”，在系统设置中允许共享后重连。',
    '系統拒絕了桌面分享。請在主機開啟「本機受控」，在系統設定中允許分享後重新連線。'],
  e_sharing: ['The Host needs permission to share its desktop. Allow sharing under remote access on the Host, then reconnect.', '主机尚未获准共享桌面，请在主机“本机被控”中允许共享后重新连接。', '主機尚未獲准分享桌面，請在主機「本機受控」中允許分享後重新連線。'],
  e_unauthorized: ['The Host declined access. Check its remote access settings and reconnect.', '主机未允许访问，请检查主机的本机被控设置后重新连接。', '主機未允許存取，請檢查主機的本機受控設定後重新連線。'],
  e_lock_timeout: ['The previous page is still closing. Wait a moment and reload this tab.', '上一页仍在关闭，请稍后刷新此标签页。', '上一頁仍在關閉，請稍後重新整理此分頁。'],
  e_duplicate: ['This visit is open in another tab. Return to that tab to continue.', '此访问已在其他标签页打开，请返回原标签页继续。', '此存取已在其他分頁開啟，請返回原分頁繼續。'],
  e_expired: ['The reconnect time has passed. Request a new code from the Host.', '重新连接的时间已过，请向主机要一个新的码。', '重新連線的時間已過，請向主機取得新碼。'],
  e_ended: ['The Host no longer allows this visit. Request a new code.', '主机已结束此次访问，请获取新码。', '主機已結束此次存取，請取得新碼。'],
  e_end_cleared: [
    'The saved visit list was cleared. Other visits will be lost on reload.',
    '已清空保存的访问列表。刷新后，其他访问也会消失。',
    '已清空儲存的存取清單。重新載入後，其他存取也會消失。'],
  e_end_storage: ['This tab could not remove the visit. Close the tab when done.', '此标签页未能清除访问记录。用完后请关闭标签页。', '此分頁未能清除存取記錄。用完後請關閉分頁。'],
  end_removed: ['Visit removed from this tab.', '已从此标签页清除访问记录。', '已從此分頁清除存取記錄。'],
  end_sent: ['End request sent to the Host.', '已向主机发送结束请求。', '已向主機傳送結束請求。'],
  e_end_offline: ['This tab could not notify the Host ({name}). End the visit there or wait up to five minutes.', '未能通知主机“{name}”。请在主机上结束访问，或等待最多 5 分钟。', '未能通知主機「{name}」。請在主機上結束存取，或等候最多 5 分鐘。'],

  key: ['Legacy session key', '会话密钥', '工作階段金鑰'],
  key_hint: [
    'On the computer you want to reach, open DeskPane, turn on remote access and copy the session key for browsers.',
    '在要访问的电脑上打开 DeskPane，开启“本机被控”，然后复制供浏览器使用的会话密钥。',
    '在要存取的電腦上開啟 DeskPane，啟用「本機受控」，然後複製供瀏覽器使用的工作階段金鑰。'],
  key_private: [
    'This legacy session key works once. Closing or reloading the page ends this session.',
    '旧版会话密钥只能使用一次，关闭或刷新页面即结束此次会话。',
    '舊版工作階段金鑰只能使用一次，關閉或重新整理頁面即結束此次工作階段。'],
  connect: ['Connect', '连接', '連線'],
  new_key: ['Enter a new key', '输入新的会话密钥', '輸入新的工作階段金鑰'],

  connecting: ['Connecting…', '正在连接…', '正在連線…'],
  connecting_hint: [
    'If the Host asks for permission, someone has to allow it there.',
    '如果主机请求授权，需要有人在主机上允许。',
    '如果主機要求授權，需要有人在主機上允許。'],
  waiting_picture: ['Waiting for the picture…', '正在等待画面…', '正在等待畫面…'],
  video_interrupted: ['Video interrupted', '画面已中断', '畫面已中斷'],
  retry_video: ['Restart video', '重新获取画面', '重新取得畫面'],
  reconnecting: ['Connection lost. Reconnecting…', '连接中断，正在重连…', '連線中斷，正在重新連線…'],
  connected: ['Connected', '已连接', '已連線'],
  disconnect: ['Disconnect', '断开连接', '中斷連線'],
  cannot_connect: ['Cannot connect', '无法连接', '無法連線'],
  session_ended: ['The session has ended', '会话已结束', '工作階段已結束'],

  control: ['Control', '键鼠控制', '鍵盤與滑鼠控制'],
  view_only: ['View only', '仅观看', '僅觀看'],
  control_on: ['Control is on. Switch to view only', '正在控制，点按切换为仅观看', '正在控制，點按切換為僅觀看'],
  control_off: ['View only. Switch to control', '仅观看，点按切换为键鼠控制', '僅觀看，點按切換為鍵盤與滑鼠控制'],
  host_paused: ['The Host has paused control', '主机已暂停控制', '主機已暫停控制'],
  display: ['Display', '显示器', '顯示器'],
  no_display: ['The Host has no display to show', '主机没有可显示的显示器', '主機沒有可顯示的顯示器'],
  sound: ['Sound', '声音', '聲音'],
  sound_on: ['Sound is on. Mute', '声音已开启，点按静音', '聲音已開啟，點按靜音'],
  sound_off: ['Muted. Turn sound on', '已静音，点按开启声音', '已靜音，點按開啟聲音'],
  sound_unsupported: ['This browser cannot play the Host’s sound', '此浏览器无法播放主机的声音', '此瀏覽器無法播放主機的聲音'],
  sound_not_shared: ['The Host does not share its sound', '主机没有共享声音', '主機沒有分享聲音'],
  sound_not_loaded: ['The sound could not be loaded. Select Sound to try again.', '无法加载声音，请点按“声音”重试', '無法載入聲音，請點按「聲音」重試'],
  sound_failed: ['The Host could not start its sound', '主机无法启动声音', '主機無法啟動聲音'],
  keyboard: ['Keyboard', '键盘', '鍵盤'],
  fullscreen: ['Full screen', '全屏', '全螢幕'],
  exit_fullscreen: ['Exit full screen', '退出全屏', '結束全螢幕'],
  show_bar: ['Show controls', '显示控制栏', '顯示控制列'],
  more: ['More', '更多', '更多'],
  touch: ['Touch', '触控', '觸控'],
  touchpad: ['Touchpad', '触控板', '觸控板'],
  direct: ['Direct', '直接点按', '直接點按'],
  bandwidth: ['Bandwidth limit', '带宽上限', '頻寬上限'],
  automatic: ['Automatic', '自动', '自動'],
  send_cad: ['Send Ctrl+Alt+Del', '发送 Ctrl+Alt+Del', '傳送 Ctrl+Alt+Del'],
  reset_zoom: ['Fit the picture', '适应窗口', '符合視窗'],
  details: ['Connection details', '连接详情', '連線詳細資料'],
  stat_path: ['Path', '路径', '路徑'],
  relay: ['Encrypted relay', '加密中继', '加密中繼'],
  public4: ['Direct · Public IPv4', '直连 · 公网 IPv4', '直連 · 公網 IPv4'],
  public6: ['Direct · Public IPv6', '直连 · 公网 IPv6', '直連 · 公網 IPv6'],
  overlay: ['Direct · VPN or shared range', '直连 · 虚拟网络或共享地址', '直連 · 虛擬網路或共用位址'],
  unknown: ['Direct · Unclassified', '直连 · 网络类型未知', '直連 · 網路類型未知'],
  stat_pair: ['Address types', '地址类型', '位址類型'],
  stat_in_video: ['Video received', '收到的视频', '收到的視訊'],
  stat_in_audio: ['Audio received', '收到的音频', '收到的音訊'],
  stat_signal: ['Signalling', '信令', '信令'],
  lan: ['Direct · LAN', '直连 · 局域网', '直連 · 區域網路'],
  checking: ['Checking direct connection', '正在检测直连', '正在偵測直連'],
  stat_drawn: ['Frames shown', '已呈现帧数', '已顯示影格數'],
  stat_input: ['Input queued', '已入队输入', '已排隊輸入'],
  stat_fallback: ['Direct connection ended', '直连结束', '直連結束'],
  stat_rtt: ['Round trip', '往返延迟', '來回延遲'],
  stat_video: ['Picture', '画面', '畫面'],
  stat_rate: ['Rate', '速率', '速率'],
  stat_no_sound: ['Sound', '声音', '聲音'],
  stat_sound: ['Sound buffer', '声音缓冲', '聲音緩衝'],
  key_bar: ['Special keys', '特殊按键', '特殊按鍵'],
  touch_help: [
    'Slide to move the pointer. Tap to click. Two fingers scroll, pinch to zoom, two-finger tap for a right click.',
    '滑动移动指针，轻点单击。双指滚动，捏合缩放，双指轻点为右键。',
    '滑動移動指標，輕點按一下。雙指捲動，捏合縮放，雙指輕點為右鍵。'],
  release_help: [
    'Press and release left Ctrl+Alt to leave the picture with the keyboard.',
    '按下并松开左侧 Ctrl+Alt，可将键盘移出画面。',
    '按下並放開左側 Ctrl+Alt，可將鍵盤移出畫面。'],
  keys_released: ['Keyboard released. Click the picture to continue', '键盘已释放，点按画面继续', '鍵盤已釋放，點按畫面繼續'],
  esc_help: ['Hold Esc to leave full screen', '长按 Esc 退出全屏', '長按 Esc 結束全螢幕'],
  not_typeable: [
    'Some characters cannot be typed as keys. Use the input method on the Host for them',
    '部分字符无法作为按键发送，请使用主机上的输入法',
    '部分字元無法作為按鍵傳送，請使用主機上的輸入法'],

  e_insecure: [
    'This page needs HTTPS, or http://localhost on this computer',
    '此页面需要通过 HTTPS 或本机的 http://localhost 打开',
    '此頁面需要透過 HTTPS 或本機的 http://localhost 開啟'],
  e_unsupported: [
    'This browser is too old. Use a current Chrome, Edge, Safari or Firefox',
    '此浏览器版本过旧，请使用新版 Chrome、Edge、Safari 或 Firefox',
    '此瀏覽器版本過舊，請使用新版 Chrome、Edge、Safari 或 Firefox'],
  e_load: ['The page could not be loaded completely. Reload it', '页面未能完整加载，请刷新', '頁面未能完整載入，請重新整理'],
  e_undecodable: ['This browser cannot decode the Host’s picture', '此浏览器无法解码主机的画面', '此瀏覽器無法解碼主機的畫面'],
  e_no_video: ['This Host does not offer network video', '此主机不提供网络视频', '此主機不提供網路視訊'],
  e_empty: ['Paste the session key first', '请先粘贴会话密钥', '請先貼上工作階段金鑰'],
  e_invalid_key: [
    'This is not a complete session key. Copy it again on the Host',
    '这不是完整的会话密钥，请在主机上重新复制',
    '這不是完整的工作階段金鑰，請在主機上重新複製'],
  e_pairing_info: [
    'This is for pairing the DeskPane app. For a browser, create a session key on the Host',
    '这是用于配对 DeskPane 应用的信息。在浏览器中使用时，请在主机上生成会话密钥',
    '這是用於配對 DeskPane 應用程式的資訊。在瀏覽器中使用時，請在主機上產生工作階段金鑰'],
  e_key_spent: [
    'This key was used, withdrawn or has expired. Create a new one on the Host',
    '此会话密钥已使用、已撤销或已过期，请在主机上重新生成',
    '此工作階段金鑰已使用、已撤銷或已過期，請在主機上重新產生'],
  e_network_unavailable: ['You are offline. Reconnect to the network and try again.', '网络已断开，请联网后重试。', '網路已中斷，請連上網路後重試。'],
  e_relay_unreachable: [
    'The relay cannot be reached. Check the network, a proxy or a content blocker',
    '无法连接中继，请检查网络、代理或内容拦截插件',
    '無法連線到中繼，請檢查網路、Proxy 或內容封鎖外掛'],
  e_host_unreachable: [
    'The Host does not answer. Make sure it is on, online and allows remote access',
    '主机没有响应，请确认它已开机、联网并开启“本机被控”',
    '主機沒有回應，請確認它已開機、連上網路並啟用「本機受控」'],
  e_host_timeout: ['The Host did not answer in time. Try again.', '主机未及时响应，请重试。', '主機未及時回應，請重試。'],
  e_connection_lost: [
    'Connection lost. The network may be down or remote access may be off on the Host. Check both and try again.',
    '连接已中断。可能是网络异常，或主机已关闭“本机被控”。请检查后重试。',
    '連線已中斷。可能是網路異常，或主機已關閉「本機受控」。請檢查後重試。'],
  e_session_busy: [
    'Another device is using this Host. Disconnect it there or try again later',
    '其他设备正在使用此主机，请先断开它或稍后重试',
    '其他裝置正在使用此主機，請先中斷它或稍後重試'],
};

let index = 0;

/** Same rule as the native clients: an explicit script wins over the region. */
export function pick(preferred) {
  for (const tag of preferred) {
    const [language, ...rest] = tag.toLowerCase().split('-');
    if (language === 'en') return 'en';
    if (language !== 'zh') continue;
    if (rest.includes('hant')) return 'zh-Hant';
    if (rest.includes('hans')) return 'zh-Hans';
    return rest.some((part) => ['tw', 'hk', 'mo'].includes(part)) ? 'zh-Hant' : 'zh-Hans';
  }
  return 'en';
}

export function setLanguage(language) {
  index = Math.max(0, Object.keys(LANGUAGES).indexOf(language));
}

export const language = () => Object.keys(LANGUAGES)[index];

export function t(key, values = {}) {
  const text = TEXT[key];
  if (!text) throw new Error(`no text for ${key}`);
  return text[index].replace(/\{(\w+)\}/g, (_, name) => values[name]);
}

export const known = (key) => key in TEXT;

/** Fills `data-t` with text, `data-t-label` with a label and a tooltip. */
export function translate(root) {
  root.documentElement?.setAttribute('lang', language());
  for (const node of root.querySelectorAll('[data-t]')) node.textContent = t(node.dataset.t);
  for (const node of root.querySelectorAll('[data-t-label]')) label(node, t(node.dataset.tLabel));
}

export function label(node, text) {
  node.setAttribute('aria-label', text);
  node.title = text;
}

export const all = TEXT;

export function sharingNotice(reason) {
  if (['deskpane:system_sharing_required', 'deskpane:sharing_required'].includes(reason)) return 'sharing';
  if (['deskpane:kde_denied', 'deskpane:system_sharing_failed', 'deskpane:sharing_identity_error'].includes(reason)) {
    return 'sharing_denied';
  }
}
