//! 天气/联网搜索分支的测试数据：合成夹具与期望值。
//!
//! **不要手改**。这份文件由 private 仓的两步生成：
//! 1. `scripts/web_tools_groundtruth.py` —— 在本进程内把 `requests.get` 换成合成夹具，
//!    直接跑参考实现 `agent/tools.py` 与 `agent/core.py 第 76-124 行`，得到每个场景的成品；
//! 2. `scripts/web_tools_literals.py` —— 把那份 JSON 转成本文件的字面量表。
//!
//! 因此每行的 `want` 都是**参考实现自己的输出**，不是人工推断的期望。
//! 页面与 JSON 都是合成的（真实 bing 页面留在 private 仓，不进公开仓）。

#[allow(unused)]
pub const QUOTE_PLUS: &[(&str, &str)] = &[
    ("成都", "%E6%88%90%E9%83%BD"),
    ("Chengdu", "Chengdu"),
    ("new york", "new+york"),
    ("a/b", "a%2Fb"),
    ("a b", "a+b"),
    ("a+b", "a%2Bb"),
    ("~-_.", "~-_."),
    ("中文 emoji 🐉", "%E4%B8%AD%E6%96%87+emoji+%F0%9F%90%89"),
    ("%", "%25"),
    ("&", "%26"),
    ("?", "%3F"),
    ("=", "%3D"),
    ("a%b", "a%25b"),
    ("🐉", "%F0%9F%90%89"),
    ("a\\b", "a%5Cb"),
    ("100%", "100%25"),
    (" ", "+"),
];

#[allow(unused)]
pub const TITLE_CITY: &[(&str, &str)] = &[
    ("  chengdu ", "Chengdu"),
    ("new york.", "New York"),
    ("  ", ""),
    ("los angeles ,", "Los Angeles"),
];

#[allow(unused)]
pub const STRIP_HTML: &[(&str, &str)] = &[
    ("  a <b>b</b> c ", "a b c"),
    ("引&ldquo;号&rdquo;", "引“号”"),
    ("a\n\t b", "a b"),
    ("", ""),
    ("&amp;&#", "&&#"),
    ("<p>x</p>", "x"),
    ("中文 <span class=q>标签</span> 尾巴 ", "中文 标签 尾巴"),
    ("&#x4F60;&#x597D;", "你好"),
];

/// (消息, is_zh, 天气命中, 搜索命中) —— 判据来自 `core.py:83-87`
#[allow(unused)]
pub const HITS: &[(&str, bool, bool, bool)] = &[
    ("今晚的风有点凉", true, false, false),
    ("成都明天天气", true, true, false),
    ("最新的新闻", true, false, true),
    ("What's the weather", false, true, false),
    ("Any news today?", false, false, true),
    ("温度", true, true, false),
    ("temperature", false, true, false),
    ("搜索一下", true, false, true),
    ("search", false, false, true),
    ("查一下成都", true, false, true),
    ("今天几点", true, false, false),
    ("heat wave 新闻", true, false, true),
];

/// (输入, 提取出的搜索话题)
#[allow(unused)]
pub const EXTRACT_SEARCH_QUERY: &[(&str, &str)] = &[
    ("请你帮我搜索一下OpenAI最新消息", "OpenAI"),
    ("帮我查一下昨天的新闻", "昨天的新闻"),
    ("搜索 红楼梦", "红楼梦"),
    ("你搜索一下林黛玉是谁", "林黛玉是谁"),
    ("百度一下WiFi怎么读", "WiFi怎么读"),
    ("查一下。", "查一下。"),
    ("", ""),
    ("最近的天气怎么样", "最近的天气怎么样"),
    ("人工智能的最新消息", "人工智能"),
    ("你帮我找找天气预报", "你帮我找找天气预报"),
    ("What is the latest on OpenAI?", "OpenAI"),
    ("search for quantum computing please", "quantum computing"),
    ("news about the moon landing", "the moon landing"),
    ("look up   ", "look up"),
    ("google Chrome download", "Chrome download"),
];

/// (输入, 提取出的城市名)
#[allow(unused)]
pub const EXTRACT_WEATHER_CITY: &[(&str, &str)] = &[
    ("查一下成都明天天气", "成都"),
    ("成都天气", "成都"),
    ("今天北京会下雨吗", "今天北京会"),
    ("上海的天气怎么样", "上海"),
    ("天气", "天气"),
    ("明天深圳气温", "明天深圳"),
    ("What's the weather in Paris today?", "Paris"),
    ("weather forecast for Tokyo", "Tokyo"),
    ("search London weather", "London"),
    ("Paris weather like", "Paris"),
    ("how is the weather in New York right now", "New York Right"),
];

/// (wttr 响应 JSON, lang=zh 成品, lang=en 成品, days=5 的成品)
#[allow(unused)]
pub const WEATHER: &[(&str, &str, &str, &str)] = &[
    (   // 全字段
      r#"{"weather": [{"date": "2026-10-15", "maxtempC": "26", "mintempC": "18", "hourly": [{"chanceofrain": "5", "windspeedKmph": "3", "lang_zh": [{"value": "多云 "}], "weatherDesc": [{"value": "Cloudy"}]}, {"chanceofrain": "5", "windspeedKmph": "3", "lang_zh": [{"value": "多云 "}], "weatherDesc": [{"value": "Cloudy"}]}, {"chanceofrain": "5", "windspeedKmph": "3", "lang_zh": [{"value": "多云 "}], "weatherDesc": [{"value": "Cloudy"}]}]}, {"date": "2026-10-16", "maxtempC": "25", "mintempC": "17", "hourly": [{"chanceofrain": "70", "windspeedKmph": "12", "weatherDesc": [{"value": "Light rain"}]}, {"chanceofrain": "70", "windspeedKmph": "12", "weatherDesc": [{"value": "Light rain"}]}]}]}"#,
      "今天(2026-10-15): 多云，18~26℃，降雨概率5%，风速3km/h\n明天(2026-10-16): Light rain，17~25℃，降雨概率70%，风速12km/h", "Today (2026-10-15): Cloudy, 18~26°C, rain 5%, wind 3km/h\nTomorrow (2026-10-16): Light rain, 17~25°C, rain 70%, wind 12km/h", "今天(2026-10-15): 多云，18~26℃，降雨概率5%，风速3km/h\n明天(2026-10-16): Light rain，17~25℃，降雨概率70%，风速12km/h"),
    (   // 单条hourly
      r#"{"weather": [{"date": "2026-10-15", "maxtempC": "9", "mintempC": "-2", "hourly": [{"chanceofrain": "0", "windspeedKmph": "1", "weatherDesc": [{"value": "Sunny"}]}]}]}"#,
      "今天(2026-10-15): Sunny，-2~9℃，降雨概率0%，风速1km/h", "Today (2026-10-15): Sunny, -2~9°C, rain 0%, wind 1km/h", "今天(2026-10-15): Sunny，-2~9℃，降雨概率0%，风速1km/h"),
    (   // 缺hourly
      r#"{"weather": [{"date": "2026-10-15", "maxtempC": "9", "mintempC": "1"}]}"#,
      "今天(2026-10-15): 未知，1~9℃，降雨概率0%，风速0km/h", "Today (2026-10-15): Unknown, 1~9°C, rain 0%, wind 0km/h", "今天(2026-10-15): 未知，1~9℃，降雨概率0%，风速0km/h"),
    (   // 空hourly
      r#"{"weather": [{"date": "2026-10-15", "maxtempC": "9", "mintempC": "1", "hourly": []}]}"#,
      "今天(2026-10-15): 未知，1~9℃，降雨概率0%，风速0km/h", "Today (2026-10-15): Unknown, 1~9°C, rain 0%, wind 0km/h", "今天(2026-10-15): 未知，1~9℃，降雨概率0%，风速0km/h"),
    (   // lang_zh是空列表
      r#"{"weather": [{"date": "2026-10-15", "maxtempC": "9", "mintempC": "1", "hourly": [{"lang_zh": [], "weatherDesc": "字符串形状"}, {"lang_zh": [], "weatherDesc": "字符串形状"}]}]}"#,
      "今天(2026-10-15): 字符串形状，1~9℃，降雨概率0%，风速0km/h", "Today (2026-10-15): 字符串形状, 1~9°C, rain 0%, wind 0km/h", "今天(2026-10-15): 字符串形状，1~9℃，降雨概率0%，风速0km/h"),
    (   // 数字而非字符串
      r#"{"weather": [{"date": "2026-10-15", "maxtempC": 26, "mintempC": 18, "hourly": [{"chanceofrain": 5, "windspeedKmph": 3.5}, {"chanceofrain": 5, "windspeedKmph": 3.5}]}]}"#,
      "今天(2026-10-15): 未知，18~26℃，降雨概率5%，风速3.5km/h", "Today (2026-10-15): Unknown, 18~26°C, rain 5%, wind 3.5km/h", "今天(2026-10-15): 未知，18~26℃，降雨概率5%，风速3.5km/h"),
    (   // 无weather键
      r#"{"nearest_area": []}"#,
      "", "", ""),
    (   // weather空数组
      r#"{"weather": []}"#,
      "", "", ""),
    (   // 四天取四天
      r#"{"weather": [{"date": "2026-10-15", "maxtempC": "2", "mintempC": "1", "hourly": [{"weatherDesc": [{"value": "x"}]}, {"weatherDesc": [{"value": "x"}]}]}, {"date": "2026-10-16", "maxtempC": "2", "mintempC": "1", "hourly": [{"weatherDesc": [{"value": "x"}]}, {"weatherDesc": [{"value": "x"}]}]}, {"date": "2026-10-17", "maxtempC": "2", "mintempC": "1", "hourly": [{"weatherDesc": [{"value": "x"}]}, {"weatherDesc": [{"value": "x"}]}]}, {"date": "2026-10-18", "maxtempC": "2", "mintempC": "1", "hourly": [{"weatherDesc": [{"value": "x"}]}, {"weatherDesc": [{"value": "x"}]}]}]}"#,
      "今天(2026-10-15): x，1~2℃，降雨概率0%，风速0km/h\n明天(2026-10-16): x，1~2℃，降雨概率0%，风速0km/h\n后天(2026-10-17): x，1~2℃，降雨概率0%，风速0km/h", "Today (2026-10-15): x, 1~2°C, rain 0%, wind 0km/h\nTomorrow (2026-10-16): x, 1~2°C, rain 0%, wind 0km/h\nDay after (2026-10-17): x, 1~2°C, rain 0%, wind 0km/h", "今天(2026-10-15): x，1~2℃，降雨概率0%，风速0km/h\n明天(2026-10-16): x，1~2℃，降雨概率0%，风速0km/h\n后天(2026-10-17): x，1~2℃，降雨概率0%，风速0km/h"),
];

/// (合成 bing 页面, 期望结果 JSON 文本) —— 期望值是 bs4 在同一份页面上跑出来的
#[allow(unused)]
pub const BING_HTML: &[(&str, &str)] = &[
    (   // caption优先
      r#"<ul>
      <li class="b_algo"><h2><a href="https://a.example/">标题<b>加粗</b>一</a></h2>
        <div class="b_caption"><p>摘<p>第一段</p>第二段</p></div></li>
    </ul>"#,
      "[{\"title\": \"标题 加粗 一\", \"link\": \"https://a.example/\", \"snippet\": \"摘 第一段 第二段\"}]"),
    (   // lineclamp兜底
      r#"<li class="b_algo"><h2><a href="https://b.example/">只有链接没有p</a></h2>
      <div class="g b_lineclamp3"><span>三段<em>式</em>摘要</span></div></li>"#,
      "[{\"title\": \"只有链接没有p\", \"link\": \"https://b.example/\", \"snippet\": \"三段 式 摘要\"}]"),
    (   // 多class词
      r#"<li class="first b_algo b_no"> <h2> <a href=" https://c.example/ "> 两头空格 </a></h2>
      <div class="b_caption"><p>带 &amp; 实体与&#159;数字</p></div></li>"#,
      "[{\"title\": \"两头空格\", \"link\": \"https://c.example/\", \"snippet\": \"带 & 实体与Ÿ数字\"}]"),
    (   // 没有h2
      r#"<li class="b_algo"><div class="b_caption"><p>没标题也该被丢掉</p></div></li>"#,
      "[]"),
    (   // 有链接无标题
      r#"<li class="b_algo"><h2><a href="https://d.example/"></a></h2><div class="b_caption"><p>s</p></div></li>"#,
      "[{\"title\": \"\", \"link\": \"https://d.example/\", \"snippet\": \"s\"}]"),
    (   // 嵌套li
      r#"<li class="b_algo"><h2><a href="https://e.example/">外</a></h2>
      <ul><li class="b_algo"><h2><a href="https://f.example/">内</a></h2></li></ul>
      <div class="b_caption"><p>外层摘要</p></div></li>"#,
      "[{\"title\": \"外\", \"link\": \"https://e.example/\", \"snippet\": \"外层摘要\"}, {\"title\": \"内\", \"link\": \"https://f.example/\", \"snippet\": \"\"}]"),
    (   // class是子串不算
      r#"<li class="notb_algo"><h2><a href="https://g.example/">g</a></a></h2></li><li class="b_algoX"><h2><a href="https://h.example/">h</a></h2></li>"#,
      "[]"),
    (   // script里的文本
      r#"<li class="b_algo"><h2><a href="https://i.example/">t<script>var x=1;</script></a></h2></li>"#,
      "[{\"title\": \"t\", \"link\": \"https://i.example/\", \"snippet\": \"\"}]"),
    (   // 单引号属性
      r#"<li class='b_algo'><h2><a href='https://j.example/'>j</a></h2></li>"#,
      "[{\"title\": \"j\", \"link\": \"https://j.example/\", \"snippet\": \"\"}]"),
    (   // 三条截断
      r#"<li class="b_algo"><h2><a href="https://k1/">k1</a></h2></li>
      <li class="b_algo"><h2><a href="https://k2/">k2</a></h2></li>
      <li class="b_algo"><h2><a href="https://k3/">k3</a></h2></li>"#,
      "[{\"title\": \"k1\", \"link\": \"https://k1/\", \"snippet\": \"\"}, {\"title\": \"k2\", \"link\": \"https://k2/\", \"snippet\": \"\"}, {\"title\": \"k3\", \"link\": \"https://k3/\", \"snippet\": \"\"}]"),
    (   // 未闭合
      r#"<li class="b_algo"><h2><a href="https://l.example/">l"#,
      "[{\"title\": \"l\", \"link\": \"https://l.example/\", \"snippet\": \"\"}]"),
];

#[allow(unused)]
pub const BING_RSS_XML: &str =
    r#"<?xml version="1.0"?>
<rss><channel>
  <item><title>带 &amp; 实体 的标题</title><link> https://m.example/ </link>
    <description><![CDATA[ 内嵌 <b>标签</b> 与 换行
  的摘要 ]]></description></item>
  <item><title>第二条</title><link>https://n.example/</link></item>
  <item><link>https://o.example/</link></item>
</channel></rss>"#;
#[allow(unused)]
pub const BING_RSS_EXPECTED: &str =
    "[{\"title\": \"带 & 实体 的标题\", \"link\": \"https://m.example/\", \"snippet\": \"内嵌 标签 与 换行 的摘要\"}, {\"title\": \"第二条\", \"link\": \"https://n.example/\", \"snippet\": \"\"}, {\"title\": \"\", \"link\": \"https://o.example/\", \"snippet\": \"\"}]";

/// 三个请求的真实 URL / 超时 / UA（`tools.py` 的拼法）
#[allow(unused)]
pub const REQUEST_SHAPES: &[(&str, u64, &str)] = &[
    ("https://wttr.in/%E6%88%90%E9%83%BD?format=j1&lang=zh", 15, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36"),
    ("https://cn.bing.com/search?q=OpenAI&setmkt=zh-CN&setlang=zh-hans", 15, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36"),
    ("https://cn.bing.com/search?q=OpenAI&format=rss&setmkt=zh-CN", 15, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36"),
];

/// 注入段全文（含开头的两个换行）。名字对应 `assemble_cases` 的场景，
/// 天气/搜索的输入分别是 `WEB_CTX` 里记的固定替身值。
#[allow(unused)]
pub const INJECTED: &[(&str, &str)] = &[
    ("zh_weather", "\n\n（天气预报（成都）：\n今天(2026-10-15): 多云，18~24℃，降雨概率20%，风速8km/h\n明天(2026-10-16): 小雨，17~22℃，降雨概率70%，风速12km/h）"), // enabled=true 有注入=true
    ("zh_weather_empty_no_search_kw", ""), // enabled=true 有注入=false
    ("zh_weather_empty_then_search", "\n\n（实时搜索结果，供回答参考；若与用户问题无关可忽略）：\n1. OpenAI 发布新模型\n   链接：https://example.com/a\n   摘要：正文摘要一\n2. 无链接的一条\n   摘要：只有摘要\n3. 无标题\n   链接：https://example.com/b\n   摘要：只有链接的"), // enabled=true 有注入=true
    ("zh_search_news", "\n\n（实时搜索结果，供回答参考；若与用户问题无关可忽略）：\n1. OpenAI 发布新模型\n   链接：https://example.com/a\n   摘要：正文摘要一\n2. 无链接的一条\n   摘要：只有摘要\n3. 无标题\n   链接：https://example.com/b\n   摘要：只有链接的"), // enabled=true 有注入=true
    ("zh_search_no_link", "\n\n（实时搜索结果，供回答参考；若与用户问题无关可忽略）：\n1. OpenAI 发布新模型\n   链接：https://example.com/a\n   摘要：正文摘要一\n2. 无链接的一条\n   摘要：只有摘要"), // enabled=true 有注入=true
    ("en_weather", "\n\n(Weather forecast for Paris:\nToday (2026-10-15): Partly cloudy, 18~24C)"), // enabled=true 有注入=true
    ("en_search", "\n\n(Live search results for reference; ignore if irrelevant to the question):\n1. OpenAI 发布新模型\n   Link: https://example.com/a\n   Snippet: 正文摘要一\n2. 无链接的一条\n   Snippet: 只有摘要\n3. (no title)\n   Link: https://example.com/b\n   Snippet: 只有链接的"), // enabled=true 有注入=true
    ("both_empty", ""), // enabled=true 有注入=false
    ("off_by_config", ""), // enabled=false 有注入=false
];

/// 天气段与搜索段各自的成品（不含前面的 `\n\n`），用于直接比 `weather_block` / `search_block`
#[allow(unused)]
pub const BLOCK_WEATHER_ZH: &str =
    "（天气预报（成都）：\n今天(2026-10-15): 多云，18~24℃，降雨概率20%，风速8km/h\n明天(2026-10-16): 小雨，17~22℃，降雨概率70%，风速12km/h）";
#[allow(unused)]
pub const BLOCK_SEARCH_ZH: &str =
    "（实时搜索结果，供回答参考；若与用户问题无关可忽略）：\n1. OpenAI 发布新模型\n   链接：https://example.com/a\n   摘要：正文摘要一\n2. 无链接的一条\n   摘要：只有摘要\n3. 无标题\n   链接：https://example.com/b\n   摘要：只有链接的";
#[allow(unused)]
pub const BLOCK_SEARCH_EN: &str =
    "(Live search results for reference; ignore if irrelevant to the question):\n1. OpenAI 发布新模型\n   Link: https://example.com/a\n   Snippet: 正文摘要一\n2. 无链接的一条\n   Snippet: 只有摘要\n3. (no title)\n   Link: https://example.com/b\n   Snippet: 只有链接的";
#[allow(unused)]
pub const WEATHER_REPORT: &str =
    "今天(2026-10-15): 多云，18~24℃，降雨概率20%，风速8km/h\n明天(2026-10-16): 小雨，17~22℃，降雨概率70%，风速12km/h";
#[allow(unused)]
pub const SEARCH_RESULTS: &str =
    "[{\"title\": \"OpenAI 发布新模型\", \"link\": \"https://example.com/a\", \"snippet\": \"正文摘要一\"}, {\"title\": \"无链接的一条\", \"link\": \"\", \"snippet\": \"只有摘要\"}, {\"title\": \"\", \"link\": \"https://example.com/b\", \"snippet\": \"只有链接的\"}]";
