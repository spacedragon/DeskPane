// The page's own text. What a Host says is translated by the shared catalog in
// `host/crates/deskpane-i18n`. Terms follow docs/languages.md.

export const LANGUAGES = { en: 'English', 'zh-Hans': '简体中文', 'zh-Hant': '繁體中文' };

const TEXT = {
  language: ['Language', '语言', '語言'],
  follow_system: ['Follow system', '跟随系统', '跟隨系統'],
  loading: ['Starting…', '正在启动…', '正在啟動…'],
  cancel: ['Cancel', '取消', '取消'],
  retry: ['Try again', '重试', '重試'],
  back: ['Back to Hosts', '返回主机列表', '返回主機清單'],
  copy: ['Copy', '复制', '複製'],
  copied: ['Copied', '已复制', '已複製'],
  copy_failed: ['Could not copy. Select the text instead', '无法复制，请手动选择文本', '無法複製，請手動選取文字'],

  hosts: ['Hosts', '主机', '主機'],
  no_hosts: ['No paired Hosts yet', '还没有已配对的主机', '尚無已配對的主機'],
  no_hosts_hint: [
    'On the computer you want to reach, open DeskPane, turn on remote access and copy the pairing info. Then add it here.',
    '在要访问的电脑上打开 DeskPane，开启“本机被控”，复制配对信息，然后在这里添加。',
    '在要存取的電腦上開啟 DeskPane，啟用「本機受控」，複製配對資訊，然後在這裡新增。'],
  connect: ['Connect', '连接', '連線'],
  remove: ['Remove', '移除', '移除'],
  remove_label: ['Remove {name}', '移除 {name}', '移除 {name}'],
  connect_label: ['Connect to {name}', '连接到 {name}', '連線到 {name}'],
  never_used: ['Not connected yet', '尚未连接过', '尚未連線過'],
  last_used: ['Last connected {time}', '上次连接：{time}', '上次連線：{time}'],

  add_host: ['Add a Host', '添加主机', '新增主機'],
  pairing_info: ['Pairing info or connection code', '配对信息或连接码', '配對資訊或連線碼'],
  pairing_info_hint: [
    'Paste everything that “Copy pairing info” gave you. It is not sent anywhere except to that Host.',
    '粘贴“复制配对信息”得到的全部内容。它只会发送给该主机。',
    '貼上「複製配對資訊」取得的完整內容。它只會傳送給該主機。'],
  pairing_code: ['6-digit pairing code', '6 位配对码', '6 位數配對碼'],
  device_name: ['Name of this browser on the Host', '此浏览器在主机上显示的名称', '此瀏覽器在主機上顯示的名稱'],
  pair: ['Pair', '配对', '配對'],
  pairing: ['Pairing…', '正在配对…', '正在配對…'],
  paired: ['Paired with {name}', '已与 {name} 配对', '已與 {name} 配對'],
  paired_linux: [
    'If this is a Linux Host that lists allowed devices, add the device ID below there before you connect.',
    '如果这是限定共享设备的 Linux 主机，请先在主机上加入下方的设备 ID，再连接。',
    '如果這是限定共享裝置的 Linux 主機，請先在主機上加入下方的裝置 ID，再連線。'],
  found_host: ['Host ID {id}', '主机 ID {id}', '主機 ID {id}'],
  code_needed: ['Enter the 6-digit pairing code', '请输入 6 位配对码', '請輸入 6 位數配對碼'],

  this_browser: ['This browser', '此浏览器', '此瀏覽器'],
  device_id: ['Device ID', '设备 ID', '裝置 ID'],
  identity_hint: [
    'The key and the pairings are stored only in this browser. Anyone who can use this browser profile can use them. On a shared computer, clear them when you are done.',
    '密钥和配对只保存在此浏览器中。能使用此浏览器配置文件的人都能使用它们。在共用电脑上，用完请清除。',
    '金鑰和配對只儲存在此瀏覽器中。能使用此瀏覽器設定檔的人都能使用它們。在共用電腦上，用完請清除。'],
  storage_hint: [
    'Safari may delete them after 7 days without a visit. Adding this page to the Home Screen avoids that.',
    'Safari 可能在 7 天未访问后删除它们。把此页面添加到主屏幕可以避免。',
    'Safari 可能在 7 天未造訪後刪除它們。將此頁面加入主畫面可以避免。'],
  clear: ['Clear this browser’s identity', '清除此浏览器的身份', '清除此瀏覽器的身分'],
  clear_title: ['Clear the identity and all pairings?', '清除身份和所有配对？', '清除身分和所有配對？'],
  clear_text: [
    'This browser will get a new device ID and has to be paired again. The Hosts still list the old device until you remove it there:',
    '此浏览器将获得新的设备 ID，需要重新配对。主机仍会列出旧设备，请在主机上移除：',
    '此瀏覽器將取得新的裝置 ID，需要重新配對。主機仍會列出舊裝置，請在主機上移除：'],
  clear_done: ['Identity and pairings cleared', '已清除身份和配对', '已清除身分和配對'],
  remove_title: ['Remove {name}?', '移除 {name}？', '移除 {name}？'],
  remove_text: [
    'This browser forgets the pairing. To withdraw its access as well, remove this device on the Host:',
    '此浏览器将忘记该配对。如需同时撤销访问权限，请在主机上移除此设备：',
    '此瀏覽器將忘記該配對。如需同時撤銷存取權，請在主機上移除此裝置：'],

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
  pair_again: ['Remove and pair again', '移除并重新配对', '移除並重新配對'],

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
  stat_rtt: ['Round trip', '往返延迟', '來回延遲'],
  stat_video: ['Picture', '画面', '畫面'],
  stat_rate: ['Rate', '速率', '速率'],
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

  other_page: ['DeskPane is open in another tab', 'DeskPane 已在另一个标签页中打开', 'DeskPane 已在另一個分頁中開啟'],
  other_page_hint: [
    'Only one tab at a time can use this browser’s identity.',
    '此浏览器的身份同一时间只能在一个标签页中使用。',
    '此瀏覽器的身分同一時間只能在一個分頁中使用。'],
  use_here: ['Use it here', '在此处使用', '在此處使用'],

  e_insecure: [
    'This page needs HTTPS, or http://localhost on this computer',
    '此页面需要通过 HTTPS 或本机的 http://localhost 打开',
    '此頁面需要透過 HTTPS 或本機的 http://localhost 開啟'],
  e_unsupported: [
    'This browser is too old. Use a current Chrome, Edge, Safari or Firefox',
    '此浏览器版本过旧，请使用新版 Chrome、Edge、Safari 或 Firefox',
    '此瀏覽器版本過舊，請使用新版 Chrome、Edge、Safari 或 Firefox'],
  e_load: ['The page could not be loaded completely. Reload it', '页面未能完整加载，请刷新', '頁面未能完整載入，請重新整理'],
  e_storage: [
    'This browser does not let the page store its identity. Leave private browsing or allow site data',
    '此浏览器不允许页面保存身份，请退出无痕模式或允许网站数据',
    '此瀏覽器不允許頁面儲存身分，請離開無痕模式或允許網站資料'],
  e_undecodable: ['This browser cannot decode the Host’s picture', '此浏览器无法解码主机的画面', '此瀏覽器無法解碼主機的畫面'],
  e_no_video: ['This Host does not offer network video', '此主机不提供网络视频', '此主機不提供網路視訊'],
  e_empty: ['Paste the pairing info first', '请先粘贴配对信息', '請先貼上配對資訊'],
  e_invalid_ticket: [
    'This is not a complete pairing info or connection code. Copy it again on the Host',
    '这不是完整的配对信息或连接码，请在主机上重新复制',
    '這不是完整的配對資訊或連線碼，請在主機上重新複製'],
  e_no_relay: [
    'This connection code works only in the same network. The Host has to be online to add its relay. Copy it again later',
    '此连接码只能在同一网络内使用。主机联网后才会加入中继信息，请稍后重新复制',
    '此連線碼只能在同一網路內使用。主機連上網路後才會加入中繼資訊，請稍後重新複製'],
  e_address_only: [
    'A browser cannot connect to an IP address. Use the pairing info of the Host',
    '浏览器无法直接连接 IP 地址，请使用主机的配对信息',
    '瀏覽器無法直接連線到 IP 位址，請使用主機的配對資訊'],
  e_identity_damaged: [
    'This browser’s identity is damaged. Clear it and pair again',
    '此浏览器的身份已损坏，请清除后重新配对',
    '此瀏覽器的身分已損毀，請清除後重新配對'],
  e_network_unavailable: ['No network connection', '没有网络连接', '沒有網路連線'],
  e_relay_unreachable: [
    'The relay cannot be reached. Check the network, a proxy or a content blocker',
    '无法连接中继，请检查网络、代理或内容拦截插件',
    '無法連線到中繼，請檢查網路、Proxy 或內容封鎖外掛'],
  e_host_unreachable: [
    'The Host does not answer. Make sure it is on, online and allows remote access',
    '主机没有响应，请确认它已开机、联网并开启“本机被控”',
    '主機沒有回應，請確認它已開機、連上網路並啟用「本機受控」'],
  e_pairing_closed: [
    'The Host closed the connection. Turn on remote access there and get a new code',
    '主机关闭了连接，请在主机上开启“本机被控”并重新获取配对码',
    '主機關閉了連線，請在主機上啟用「本機受控」並重新取得配對碼'],
  e_pairing_incomplete: ['Pairing was not completed. Try again', '配对未完成，请重试', '配對未完成，請重試'],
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
