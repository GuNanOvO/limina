use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Zh,
}

impl Lang {
    pub fn from_code(code: &str) -> Self {
        if code.eq_ignore_ascii_case("zh") || code.to_ascii_lowercase().starts_with("zh-") {
            Self::Zh
        } else {
            Self::En
        }
    }
}

static LANGUAGE: AtomicU8 = AtomicU8::new(1);

pub fn set_lang(lang: Lang) {
    LANGUAGE.store(if lang == Lang::Zh { 1 } else { 0 }, Ordering::Relaxed);
}

pub fn lang() -> Lang {
    if LANGUAGE.load(Ordering::Relaxed) == 1 {
        Lang::Zh
    } else {
        Lang::En
    }
}

/// Translate a fixed UI string. Unknown technical strings stay unchanged.
pub fn t(text: impl AsRef<str>) -> String {
    if lang() == Lang::En {
        return text.as_ref().to_owned();
    }
    translate(text.as_ref()).unwrap_or_else(|| text.as_ref().to_owned())
}

pub fn tr(en: &'static str, zh: &'static str) -> &'static str {
    if lang() == Lang::Zh { zh } else { en }
}

fn translate(text: &str) -> Option<String> {
    let out = match text {
        "Status" => "状态",
        "Layout" => "布局",
        "Settings" => "设置",
        "daemon online" => "服务在线",
        "daemon offline" => "服务离线",
        "Daemon offline" => "服务未运行",
        "No daemon connection" => "无法连接后台服务",
        "Start the local service, then retry. Pairing and layout controls stay available once it responds." => {
            "请启动本机服务后重试。服务恢复后即可继续配对和布局。"
        }
        "Initialize" => "启动服务",
        "Retry" => "重试",
        "This screen has input" => "本屏幕正在接收输入",
        "Remote screen has input" => "远端屏幕正在接收输入",
        "Limina is stopped" => "Limina 已停止",
        "Keyboard and pointer stay on this machine." => "键盘和指针保留在本机。",
        "Keyboard and pointer are on the paired screen. Use the edge to bring them back." => {
            "键盘和指针在配对屏幕上，移动到边缘即可切回。"
        }
        "Capture and forwarding are off. Local input stays on this machine." => {
            "输入捕获与转发已关闭，本地输入保留在本机。"
        }
        "CAPTURE" => "捕获",
        "LINK" => "连接",
        "MACHINES" => "设备",
        "PEER" => "对端",
        "LOCK" => "锁定",
        "Not reported" => "未报告",
        "connected" => "已连接",
        "not connected" => "未连接",
        "suspended" => "已暂停",
        "active" => "运行中",
        "Pair a device" => "配对设备",
        "Pair a machine…" => "配对设备…",
        "Disconnect" => "断开连接",
        "Reconnect" => "重新连接",
        "Resume capture" => "恢复捕获",
        "Close" => "关闭",
        "EMERGENCY FOCUS" => "紧急焦点",
        "CAPTURE PAUSED" => "捕获已暂停",
        "Local input is not forwarded" => "本地输入不再转发",
        "Ctrl + Alt + Shift + F12" => "Ctrl + Alt + Shift + F12",
        "INPUT STAYS ON THIS SCREEN" => "输入保留在本屏幕",
        "INPUT ROUTED TO PAIRED MACHINE" => "输入已路由到配对屏幕",
        "THIS SCREEN" => "本屏幕",
        "LOCAL NODE" => "本机",
        "PEER FOCUS" => "对端焦点",
        "PEER STANDBY" => "对端待机",
        "NO PAIR" => "未配对",
        "This screen" => "本屏幕",
        "not paired" => "未配对",
        "Pair two equal nodes. One shows a code; the other enters it." => {
            "配对两台对等设备：一台显示配对码，另一台输入。"
        }
        "Any member of the active network can show a code; the joiner enters it and is admitted to the whole network." => {
            "活动网络内任一成员都可显示配对码；加入方输入后会获准进入整个网络。"
        }
        "SHOW THIS CODE ON THE OTHER NODE" => "在另一台设备上输入此配对码",
        "Listening on" => "监听于",
        "Network {name}" => "网络 {name}",
        "Listening on {}" => "监听于 {}",
        "Back" => "返回",
        "Cancel" => "取消",
        "waiting for the other node…" => "正在等待另一台设备…",
        "Show a code here" => "在此显示配对码",
        "Or connect to another node" => "或连接到另一台设备",
        "Scan LAN" => "扫描局域网",
        "searching…" => "搜索中…",
        "ADDRESS" => "地址",
        "CODE" => "配对码",
        "Pair" => "配对",
        "THIs  NODE" => "本节点",
        "THIS  NODE" => "本节点",
        "OTHER  NODE" => "另一节点",
        "Screen arrangement" => "屏幕排列",
        "Moving the pointer across an assigned edge moves keyboard and pointer control." => {
            "指针越过已分配边缘时，键盘和指针控制会切换。"
        }
        "Edges are bilateral: this screen's Left becomes the paired screen's Right, and vice versa." => {
            "边缘是双向的：本屏幕的左边对应配对屏幕的右边，反之亦然。"
        }
        "BILATERAL EDGE MAP" => "双边边缘图",
        "ASSIGNED EDGES" => "已分配边缘",
        "Unassigned" => "未分配",
        "Apply arrangement" => "应用排列",
        "Each edge needs a different machine" => "每条边缘需要使用不同设备",
        "A machine can sit on only one edge. Unassigned edges do not trigger focus." => {
            "一台设备只能占用一条边缘；未分配边缘不会触发焦点切换。"
        }
        "Advanced edge syntax" => "高级边缘语法",
        "Apply advanced text" => "应用高级文本",
        "No paired machines" => "尚未配对设备",
        "Pair a machine first, then place it on an edge of this screen." => {
            "请先配对设备，再将它放到本屏幕的边缘。"
        }
        "connected · {reciprocal}" => "已连接 · {reciprocal}",
        "offline · {reciprocal}" => "离线 · {reciprocal}",
        "peer left" => "对端左边",
        "peer right" => "对端右边",
        "peer top" => "对端上方",
        "peer bottom" => "对端下方",
        "Top edge" => "上边缘",
        "Left edge" => "左边缘",
        "Right edge" => "右边缘",
        "Bottom edge" => "下边缘",
        "Unplaced" => "未放置",
        "Start Limina at login" => "登录时启动 Limina",
        "Control how Limina starts and how it resumes capture." => {
            "控制 Limina 的启动与捕获恢复方式。"
        }
        "Capture is suspended. Resume from Status after closing Settings." => {
            "捕获已暂停。关闭设置后可在状态页恢复。"
        }
        "Quit stops the daemon and input helper. Keeping it in the tray leaves a background process." => {
            "退出会停止后台服务与输入助手；留在托盘则保留后台进程。"
        }
        "Keep in tray" => "留在托盘",
        "Quit Limina" => "退出 Limina",
        "Stopping Limina…" => "正在停止 Limina…",
        "Device topology" => "设备拓扑",
        "Each machine is a device card. Its four sides show the neighbour on that edge; the list is shared by every member." => {
            "每台设备是一张设备卡，四个方向显示该边的邻居；列表由所有成员共享。"
        }
        "DEVICES" => "设备列表",
        "THIS NODE" => "本机",
        "online" => "在线",
        "offline" => "离线",
        "Left" => "左",
        "Right" => "右",
        "Top" => "上",
        "Bottom" => "下",
        "LEFT" => "左",
        "RIGHT" => "右",
        "TOP" => "上",
        "BOTTOM" => "下",
        "paired" => "已配对",
        "Every machine is one card. Its four sides show the neighbour on that edge; the graph is shared by every member." => {
            "每台设备是一张卡片，四边显示该方向的邻居；所有成员共享同一张拓扑图。"
        }
        "No active network" => "没有活动网络",
        "Pair a device to create a network, or activate a stored one below." => {
            "配对设备以创建网络，或在下方激活已保存的网络。"
        }
        "Topology is not available yet." => "拓扑尚未就绪。",
        "ACTIVE NETWORK" => "活动网络",
        "ASSIGNED SIDES" => "已分配方向",
        "Selecting a neighbour also clears the opposite side on that machine. Unassigned sides never hand off focus." => {
            "选择邻居时会同时清理对端的相对方向；未分配方向不会触发焦点切换。"
        }
        "New network" => "新建网络",
        "Leave network" => "离开网络",
        "Close network for everyone" => "为所有成员关闭网络",
        "Close network" => "关闭网络",
        "OTHER NETWORKS" => "其他网络",
        "inactive" => "未激活",
        "Activate" => "激活",
        "Confirm network action" => "确认网络操作",
        "This node leaves the active network and removes its local pairings for it. Other stored networks stay inactive." => {
            "本机将离开活动网络并删除该网络的本地配对；其他已保存网络保持未激活。"
        }
        "This dissolves the network for every member. All members disconnect and the network id becomes a permanent tombstone." => {
            "这会为所有成员解散该网络：所有成员断开，该网络 ID 永久作废。"
        }
        "Confirm" => "确认",
        "NETWORK" => "网络",
        "Pause" => "暂停",
        "members" => "台设备",
        "this node" => "本机",
        "Network layout" => "网络布局",
        "Device topology is shared." => "设备拓扑由所有成员共享。",
        "Resume capture on launch" => "启动后自动恢复捕获",
        "Language" => "语言",
        "System services are started by the launcher when needed." => "系统服务由启动器按需启动。",
        "Autostart launches the tray and edge bridge only. The privileged daemon/helper stay off until explicit setup or a manual start." => {
            "自启只启动托盘和边缘桥接；特权后台服务与输入助手需显式初始化或手动启动。"
        }
        _ => return None,
    };
    Some(out.to_owned())
}
