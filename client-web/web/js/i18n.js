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

  key: ['Session key', '临时连接码', '臨時連線碼'],
  key_hint: [
    'On the computer you want to reach, open DeskPane, turn on remote access and choose “Create and copy session key”.',
    '在要访问的电脑上打开 DeskPane，开启“本机被控”，然后选择“生成并复制临时连接码”。',
    '在要存取的電腦上開啟 DeskPane，啟用「本機受控」，然後選擇「產生並複製臨時連線碼」。'],
  key_private: [
    'The key works once and only for this page. Nothing is saved in this browser, and closing or reloading the page ends the session.',
    '临时连接码只能使用一次，且只对此页面有效。此浏览器不会保存任何凭据，关闭或刷新页面即结束会话。',
    '臨時連線碼只能使用一次，且只對此頁面有效。此瀏覽器不會儲存任何憑證，關閉或重新整理頁面即結束工作階段。'],
  connect: ['Connect', '连接', '連線'],
  new_key: ['Enter a new key', '输入新的连接码', '輸入新的連線碼'],

  connecting: ['Connecting…', '正在连接…', '正在連線…'],
  connecting_hint: [
    'If the Host asks for permission, someone has to allow it there.',
    '如果主机请求授权，需要有人在主机上允许。',
    '如果主機要求授權，需要有人在主機上允許。'],
  waiting_picture: ['Waiting for the picture…', '正在等待画面…', '正在等待畫面…'],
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
  public4: ['WebRTC · Public IPv4', 'WebRTC · 公网 IPv4', 'WebRTC · 公網 IPv4'],
  public6: ['WebRTC · Public IPv6', 'WebRTC · 公网 IPv6', 'WebRTC · 公網 IPv6'],
  overlay: ['WebRTC · VPN or shared range', 'WebRTC · 虚拟网络或共享地址', 'WebRTC · 虛擬網路或共用位址'],
  unknown: ['WebRTC · Unclassified', 'WebRTC · 网络类型未知', 'WebRTC · 網路類型未知'],
  stat_signal: ['Signalling', '信令', '信令'],
  lan: ['WebRTC · LAN', 'WebRTC · 局域网', 'WebRTC · 區域網路'],
  checking: ['Checking WebRTC', '正在检测直连', '正在偵測直連'],
  stat_drawn: ['Frames shown', '已呈现帧数', '已顯示影格數'],
  stat_input: ['Input queued (DataChannel)', '已入队输入（数据通道）', '已排隊輸入（資料通道）'],
  stat_fallback: ['WebRTC ended', '直连结束', '直連結束'],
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
  e_empty: ['Paste the session key first', '请先粘贴临时连接码', '請先貼上臨時連線碼'],
  e_invalid_key: [
    'This is not a complete session key. Copy it again on the Host',
    '这不是完整的临时连接码，请在主机上重新复制',
    '這不是完整的臨時連線碼，請在主機上重新複製'],
  e_pairing_info: [
    'This is for pairing the DeskPane app. For a browser, create a session key on the Host',
    '这是用于配对 DeskPane 应用的信息。在浏览器中使用时，请在主机上生成临时连接码',
    '這是用於配對 DeskPane 應用程式的資訊。在瀏覽器中使用時，請在主機上產生臨時連線碼'],
  e_key_spent: [
    'This key was used, withdrawn or has expired. Create a new one on the Host',
    '此连接码已使用、已撤销或已过期，请在主机上重新生成',
    '此連線碼已使用、已撤銷或已過期，請在主機上重新產生'],
  e_network_unavailable: ['No network connection', '没有网络连接', '沒有網路連線'],
  e_relay_unreachable: [
    'The relay cannot be reached. Check the network, a proxy or a content blocker',
    '无法连接中继，请检查网络、代理或内容拦截插件',
    '無法連線到中繼，請檢查網路、Proxy 或內容封鎖外掛'],
  e_host_unreachable: [
    'The Host does not answer. Make sure it is on, online and allows remote access',
    '主机没有响应，请确认它已开机、联网并开启“本机被控”',
    '主機沒有回應，請確認它已開機、連上網路並啟用「本機受控」'],
  e_host_timeout: ['The Host did not answer in time', '主机未及时响应', '主機未及時回應'],
  e_connection_lost: ['The connection was lost', '连接已中断', '連線已中斷'],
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
