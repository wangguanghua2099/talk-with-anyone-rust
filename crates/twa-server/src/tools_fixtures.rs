//! 由 `twa-contract-private/scripts/tools_literals.py` 从 `contract/tools_groundtruth.json`
//! 生成，**不要手改**（那份 JSON 是跑参考实现 `agent/tools.py` / `routes/tools.py` 得到的）。

/// 页面 → 正文。期望值 = 参考实现 `fetch_web_content` 在本进程 monkeypatch 出同一页面后的返回值。
pub const WEB_PAGES: &[(&str, &str, &str)] = &[
    ("blocks", "<p>a</p><p>b</p>", "a\nb"),  // 块边界用 \n 连接（不是空格）
    ("inline_tail", "<div><span>x</span> y</div>", "x\ny"),  // 行内嵌套 + 尾随空白会被 strip 掉再连
    ("blank_nodes", "<div>  </div><p>ok</p>", "ok"),  // 纯空白节点整条跳过，不留空行
    ("script_in_a", "<a>t<script>var x=1;</script></a>", "t"),  // script 文本不进气
    ("style", "<style>p{color:red}</style><h1>H</h1>", "H"),  // style 同
    ("comment", "<!-- c --><p>P</p>", "P"),  // 注释不进气
    ("title_counts", "<title>T</title><body>B</body>", "T\nB"),  // title 是正文，计入
    ("entities", "<p>&amp; &#20013; &copy; &nbsp;x</p>", "& 中 ©  x"),  // 数字实体 + 命名实体 + nbsp 原样留着
    ("list", "<ul><li>1</li><li>2</li></ul>", "1\n2"),  // 列表项各一行
    ("unclosed", "<p>unclosed", "unclosed"),  // 未闭合标签
    ("gt_in_attr", "<a href='x>y'>L</a>", "L"),  // 属性值里带 > 不能把标签切错
    ("empty", "", ""),  // 空页面
    ("bare_text", "plain text", "plain text"),  // 没有标签的裸文本
    ("only_br", "<br>", ""),  // 只有空元素
    ("pre_strip", "<pre>  keep  </pre>", "keep"),  // pre 里的空白也照 strip=True 去掉
    ("nbsp_only", "<p>&nbsp;</p>", ""),  // 只有一个 nbsp：strip() 会不会把它当空白删掉
    ("crlf_source", "<p>a\r\nb</p>", "a\r\nb"),  // 源文本自带 CRLF
];

/// 截断那一条：`[:5000]` 按**码点**切，不是按字节。
pub const TRUNCATE: (usize, usize, &str, &str) = (8000, 5000, "字x字x字x字x字x字x", "字x字x字x字x字x字x");

/// URL → 拒绝文案（**不含** `抓取失败: ` 前缀）。`None` 表示参考实现那边不发拒绝、真去请求。
pub const URL_REFUSAL: &[(&str, Option<&str>)] = &[
    ("", Some("Invalid URL '': No scheme supplied. Perhaps you meant https://?")),  // MissingSchema
    ("example.com", Some("Invalid URL 'example.com': No scheme supplied. Perhaps you meant https://example.com?")),  // MissingSchema
    ("http://", Some("Invalid URL 'http://': No host supplied")),  // InvalidURL
    ("https://", Some("Invalid URL 'https://': No host supplied")),  // InvalidURL
    ("ftp://x/y", Some("No connection adapters were found for 'ftp://x/y'")),  // InvalidSchema
    ("file:///etc/passwd", Some("No connection adapters were found for 'file:///etc/passwd'")),  // InvalidSchema
    ("gopher://127.0.0.1:1", Some("No connection adapters were found for 'gopher://127.0.0.1:1'")),  // InvalidSchema
    ("HTTP://EXAMPLE.COM", None),  // 参考实现这里真发了请求
    ("http:///path", Some("Invalid URL 'http:///path': No host supplied")),  // InvalidURL
    ("://x", Some("No connection adapters were found for '://x'")),  // InvalidSchema
];

/// 上传正文的解码表。`bytes` 是原始字节，`expect` 是**参考实现**那条
/// `raw.decode("utf-8")` 失败退 `raw.decode("gbk", errors="replace")` 的返回值。
/// 分岔点写在注释里（`encoding_rs` 的 GBK 是 WHATWG 版，与 CPython 的 `gbk` 编解码器
/// 在**非法字节**上不同——与第 16 项 gb18030 那条同源）。
pub const UPLOAD_DECODE: &[(&str, &[u8], &str)] = &[
    ("ascii", &[104, 101, 108, 108, 111, 32, 119, 111, 114, 108, 100], "hello world"),  // 纯 ASCII（utf-8 第一分支）
    ("utf8_zh", &[232, 141, 183, 229, 161, 152, 230, 156, 136, 232, 137, 178, 239, 188, 140, 230, 173, 163, 230, 150, 135, 231, 172, 172, 228, 184, 128, 230, 174, 181, 227, 128, 130], "荷塘月色，正文第一段。"),  // UTF-8 中文（走第一分支）（utf-8 第一分支）
    ("gbk_zh", &[186, 201, 204, 193, 212, 194, 201, 171, 163, 172, 213, 253, 206, 196, 181, 218, 210, 187, 182, 206, 161, 163], "荷塘月色，正文第一段。"),  // GBK 中文（退到第二分支）
    ("gbk_half", &[213, 253, 206], "正�"),  // GBK 半个序列（尾部截断）；期望里含 U+FFFD → 非法字节支路，分岔候选
    ("lone_80", &[128], "�"),  // 裸 0x80：两个编解码器行为不同；期望里含 U+FFFD → 非法字节支路，分岔候选
    ("bom", &[239, 187, 191, 229, 188, 128, 229, 164, 180], "﻿开头"),  // 带 BOM（utf-8 第一分支）
    ("empty", &[], ""),  // 零字节（utf-8 第一分支）
    ("crlf", &[108, 105, 110, 101, 49, 13, 10, 108, 105, 110, 101, 50, 13, 10], "line1\r\nline2\r\n"),  // CRLF（utf-8 第一分支）
    ("nul", &[97, 0, 98], "a\u{0}b"),  // 中间有 NUL（utf-8 第一分支）
    ("mixed_bad", &[228, 189, 160, 255, 254], "浣���"),  // 合法 UTF-8 后跟非法字节（utf-8 分支整体失败）；期望里含 U+FFFD → 非法字节支路，分岔候选
    ("p_a1_80", &[161, 128], "��"),  // 0xA1 后跟 0x80；期望里含 U+FFFD → 非法字节支路，分岔候选
    ("p_80_41", &[128, 65], "�A"),  // 0x80 后跟 ASCII；期望里含 U+FFFD → 非法字节支路，分岔候选
    ("p_e4_80", &[228, 128], "鋩"),  // 0xE4 后跟 0x80
    ("p_80_80", &[128, 128], "��"),  // 两个 0x80；期望里含 U+FFFD → 非法字节支路，分岔候选
    ("p_ab80cd", &[97, 98, 128, 99, 100], "ab�cd"),  // 夹在 ASCII 中间的 0x80；期望里含 U+FFFD → 非法字节支路，分岔候选
    ("p_81_80", &[129, 128], "亐"),  // 0x81 后跟 0x80
];

/// 内网拦截表。**这张是手写期望**（参考实现没有对应行为，它什么地址都打），
/// 对应偏离白名单第 22 项；文案形状沿用现役那句 `抓取失败: {原因}`。
pub const BLOCKED_URLS: &[(&str, &str)] = &[
    ("http://127.0.0.1:7862/api/info", "127.0.0.1"),
    ("http://localhost/x", "localhost"),
    // 10/8 与 192.168/16 与下面两条走的是 `Ipv4Addr::is_private()` 同一个分支，样例取 /12 的两端
    ("http://172.20.30.40/x", "172.20.30.40"),
    ("http://172.16.0.9/x", "172.16.0.9"),
    ("http://172.31.255.254:7862/api/config", "172.31.255.254"),
    ("http://169.254.169.254/latest/meta-data/", "169.254.169.254"),
    ("http://[::1]:7862/x", "::1"),
    ("http://0.0.0.0/x", "0.0.0.0"),
    ("http://100.64.5.6/x", "100.64.5.6"),
];

/// 允许放行的对照（公网字面地址与正常域名），别把判据写太宽把自己的功能挡了。
pub const ALLOWED_URLS: &[&str] = &[
    "http://example.com/",
    "https://cn.bing.com/search?q=x",
    "http://1.1.1.1/x",
    "https://93.184.216.34/x",
    "http://example.com:8080/p",
    "https://user:pass@sub.example.com/a?b=1",
];
