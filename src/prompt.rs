use crate::{
    config::{Mode, PromptConfig},
    quality,
    store::Turn,
};
use anyhow::{Context, Result, bail, ensure};
use whatlang::Lang;

pub(crate) const DEFAULT_TEMPLATE: &str = include_str!("default_prompt.xml");
pub(crate) const LANGUAGE_ERROR: &str =
    "Language detection error, please specify input language explicitly.";

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Role {
    #[serde(rename = "ME→Counterpart")]
    Outgoing,
    #[serde(rename = "Counterpart→ME")]
    Incoming,
    Unknown,
}

impl Role {
    fn task(self) -> &'static str {
        match self {
            Self::Outgoing => "ME to Counterpart",
            Self::Incoming => "Counterpart to ME",
            Self::Unknown => "Unknown",
        }
    }

    fn history(self) -> &'static str {
        match self {
            Self::Outgoing => "ME→Counterpart",
            Self::Incoming => "Counterpart→ME",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Direction {
    pub source: Option<Lang>,
    pub target: Lang,
    pub role: Role,
}

pub(crate) fn direction(text: &str, mode: &Mode, settings: &quality::Settings) -> Direction {
    direction_with_options(text, mode, settings, false)
}

pub(crate) fn direction_with_options(
    text: &str,
    mode: &Mode,
    settings: &quality::Settings,
    direction_detection: bool,
) -> Direction {
    let source = if direction_detection && settings.skip_source_detection(mode.source, mode.target)
    {
        settings.detect_without_hint(text)
    } else {
        settings.detect(text, mode.source)
    };
    let (target, role) = match source {
        Some(lang) if lang == mode.source => (mode.target, Role::Outgoing),
        Some(lang) if lang == mode.target => (mode.source, Role::Incoming),
        _ => (mode.fallback, Role::Unknown),
    };
    app_log!(
        debug,
        "翻译方向已确定：检测={}，目标={}，角色={}，原因={}",
        source.map_or("unknown", |lang| lang.code()),
        target.code(),
        match role {
            Role::Outgoing => "发出",
            Role::Incoming => "接收",
            Role::Unknown => "未知",
        },
        match role {
            Role::Outgoing => "匹配模式原语言",
            Role::Incoming => "匹配模式目标语言",
            Role::Unknown if source.is_some() => "模式外语言使用回退目标",
            Role::Unknown => "语言不确定使用回退目标",
        }
    );
    Direction {
        source,
        target,
        role,
    }
}

fn language_name(lang: Lang) -> &'static str {
    match lang {
        Lang::Cmn => "Chinese",
        Lang::Khm => "Cambodian",
        _ => lang.eng_name(),
    }
}

pub(crate) fn language_code(lang: Lang) -> &'static str {
    language_data(lang).0
}

// Upstream joins each language's tone categories in order and escapes punctuation as regex literals.
fn language_data(lang: Lang) -> (&'static str, &'static str) {
    match lang {
        Lang::Cmn => (
            "zh",
            r"哈|哈哈|嘻嘻|嘿嘿|好耶|太棒了|开心|真好|绝了|芜湖|起飞|哼|切|怒|可恶|气死我了|草|我靠|妈的|滚|呜|呜呜呜|泪目|难过|伤心|唉|嗐|麻了|哇|呀|哟|哇塞|咦|欸|哎呀|哎哟|我趣|嗯|哦|嘛|吧|呢|啦|呵|呸|哎|啧|啧啧|呃|额|啊对对对",
        ),
        Lang::Eng => (
            "en",
            r"lol|lmao|rofl|haha|hehe|yay|awesome|cool|great|lit|dope|sick|grr|ugh|furious|annoyed|damn|hell|pissed|screw\ you|sigh|sad|crying|alas|bummer|omg|wow|oops|gee|holy\ cow|no\ way|yeah|duh|meh|smh|tsk|ew|nah|whatever|bruh|welp",
        ),
        Lang::Jpn => (
            "ja",
            r"w|ww|www|笑|草|（笑）|やったー|最高|うれしい|神|マジ卍|ちっ|むかつく|うざい|おこ|キレそう|くそ|ふざけんな|はぁ|ふぅ|悲しい|泣ける|ぴえん|えっ|あっ|まじ|えー|は\?|嘘|乙|うぽつ|うーん|ふーん|まあ|なるほど",
        ),
        Lang::Kor => (
            "ko",
            r"ㅋ|ㅋㅋ|ㅎ|ㅎㅎ|헤|아싸|대박|짱|오예|개꿀|ㅡㅡ|화나|빡쳐|짜증나|미쳤어|아오|씨발|개빡치네|ㅜ|ㅠㅠ|슬퍼|슬프다|아쉽다|헐|헉|대박|진짜\?|아|네|음|글쎄|흠|에휴|으|쯧|쯧쯧|하|허",
        ),
        Lang::Deu => (
            "de",
            r"haha|hehe|toll|super|geil|spitze|grr|wütend|sauer|genervt|verdammt|scheiße|seufz|traurig|schnief|ach\ je|oha|ach|wow|echt\?|krass|ne|ja|doch|mal|naja|schon|halt|tja|pff|hm|achso",
        ),
        Lang::Fra => (
            "fr",
            r"lol|mdr|ptdr|haha|génial|super|cool|nickel|pff|fâché|énervé|merde|putain|ça\ suffit|soupir|triste|mince|zut|oh|ah|ouah|la\ vache|c'est\ pas\ vrai|hein|quoi|eh\ bien|ben|ouais|bah|bof|tss|oups",
        ),
        Lang::Spa => (
            "es",
            r"jaja|jeje|genial|guay|chévere|qué\ bueno|grr|enfadado|enojado|molesto|joder|mierda|coño|suspiro|triste|qué\ pena|dios|guau|ay|ostia|no\ me\ digas|eh|pues|vale|no|bueno|venga|uff|pff|bah|ajá|oye|hmm",
        ),
        Lang::Ita => (
            "it",
            r"haha|hehe|grande|figo|bello|che\ figata|grr|arrabbiato|infastidito|cazzo|merda|sospiro|triste|peccato|uffa|oddio|wow|ops|caspita|davvero\?|eh|beh|dai|cioè|uff|mah|bah|tsk|eh\ già|boh|vabbè",
        ),
        Lang::Por => (
            "pt",
            r"haha|hehe|rsrs|kkk|legal|massa|daora|show|grr|bravo|irritado|nervoso|porra|merda|caralho|suspiro|triste|que\ pena|mds|nossa|opa|eita|caraca|né|pois|então|ué|aff|pff|tsc|bah",
        ),
        Lang::Rus => (
            "ru",
            r"хаха|хехе|круто|супер|класс|отлично|злой|бесит|раздражает|блин|черт|сука|эх|эхх|грустно|жаль|ого|ой|ай|ничего\ себе|ну|да|же|ага|угу|фу|хм|тьфу",
        ),
        Lang::Vie => (
            "vi",
            r"hihi|hehe|tuyệt|sướng|vui|đã|hừ|tức|giận|điên|chết\ tiệt|đm|huhu|hic|buồn|khóc|chán|á|chời|trời|ôi|ặc|thật\ á\?|ạ|nhé|nha|ấy|ơi|haiz|haizz|ờ|ớ",
        ),
        Lang::Tha => (
            "th",
            r"ฮ่าฮ่า|ฮิฮิ|555|สุดยอด|เจ๋ง|ดีใจ|เริ่ด|โกรธ|โมโห|หงุดหงิด|ชิ|แม่ง|ให้ตายสิ|เศร้า|ร้องไห้|เฮ้อ|เสียใจ|โห|โอ้|เห้ย|จริงดิ|นะ|ค่ะ|ครับ|จ้า|ล่ะ|จ้ะ|จ๊ะ|เหอะ|เซ็ง",
        ),
        Lang::Ara => (
            "ar",
            r"هههه|رائع|حلو|جميل|عظيم|غاضب|منزعج|تبا|اللعنة|آه|حزين|يا\ للحسرة|أوه|يا\ إلهي|يا\ ساتر|عجبا|والله|يعني|طيب|حسناً|تمام|أف|هه|بس|عادي",
        ),
        Lang::Khm => (
            "km",
            r"ហាហា|ហិហិ|ល្អណាស់|សប្បាយ|สุดยอด|ខឹង|โมโห|តូចចិត្ត|เสียใจ|អូ|អ្ហា៎|ពិតមែនឬ\?|ណា|ទេ|ហើយ|ចា៎|បាទ|ហ្នឹងហើយ",
        ),
        other => (other.code(), ""),
    }
}

const FIELDS: &[&str] = &[
    "input_lang",
    "output_lang",
    "dialogue_direction",
    "style_instruction",
    "default_lang",
    "actual_source_tone",
    "actual_target_tone",
    "dialogue_history",
    "direction_role",
    "original_text",
];

enum Chunk<'a> {
    Literal(&'a str),
    Field(&'a str),
}

fn walk(mut text: &str, mut emit: impl FnMut(Chunk<'_>)) -> Result<()> {
    while let Some(at) = text.find(['{', '}']) {
        let (before, rest) = text.split_at(at);
        emit(Chunk::Literal(before));
        if rest.starts_with("{{") || rest.starts_with("}}") {
            emit(Chunk::Literal(&rest[..1]));
            text = &rest[2..];
            continue;
        }
        ensure!(
            rest.starts_with('{'),
            "提示词有未配对的右花括号；字面量用 }}}}"
        );
        let (name, after) = rest[1..].split_once('}').context("提示词有未闭合的变量")?;
        if !FIELDS.contains(&name) {
            bail!("提示词含未知变量；可用变量：{}", FIELDS.join("、"));
        }
        emit(Chunk::Field(name));
        text = after;
    }
    emit(Chunk::Literal(text));
    Ok(())
}

pub(crate) fn validate(template: &str) -> Result<()> {
    let mut has_source = false;
    walk(template, |chunk| {
        has_source |= matches!(chunk, Chunk::Field("original_text"))
    })?;
    ensure!(
        has_source,
        "提示词必须包含 {{original_text}}，否则模型收不到原文"
    );
    Ok(())
}

enum Part {
    Literal(String),
    Input,
    Output,
    Fallback,
    Direction,
    Style,
    SourceTone,
    TargetTone,
    History,
    Role,
    Original,
}

pub(crate) struct Compiled {
    parts: Vec<Part>,
    tones: std::collections::HashMap<String, String>,
    template_len: usize,
    history_slots: usize,
}

impl Compiled {
    pub(crate) fn new(config: &PromptConfig) -> Result<Self> {
        let mut parts = Vec::new();
        walk(&config.template, |chunk| {
            let part = match chunk {
                Chunk::Literal("") => return,
                Chunk::Literal(text) => {
                    if let Some(Part::Literal(previous)) = parts.last_mut() {
                        previous.push_str(text);
                        return;
                    }
                    Part::Literal(text.to_owned())
                }
                Chunk::Field("input_lang") => Part::Input,
                Chunk::Field("output_lang") => Part::Output,
                Chunk::Field("default_lang") => Part::Fallback,
                Chunk::Field("dialogue_direction") => Part::Direction,
                Chunk::Field("style_instruction") => Part::Style,
                Chunk::Field("actual_source_tone") => Part::SourceTone,
                Chunk::Field("actual_target_tone") => Part::TargetTone,
                Chunk::Field("dialogue_history") => Part::History,
                Chunk::Field("direction_role") => Part::Role,
                Chunk::Field("original_text") => Part::Original,
                Chunk::Field(_) => unreachable!(),
            };
            parts.push(part);
        })?;
        ensure!(
            parts.iter().any(|part| matches!(part, Part::Original)),
            "提示词必须包含 {{original_text}}，否则模型收不到原文"
        );
        let tones: std::collections::HashMap<String, String> = config
            .tone_particles
            .iter()
            .map(|(code, tones)| {
                let mut rendered = String::new();
                for (i, tone) in tones.iter().enumerate() {
                    if i != 0 {
                        rendered.push('|');
                    }
                    for ch in tone.chars() {
                        if "\\.^$*+?{}[]|()-#&~ \t\n\r".contains(ch) {
                            rendered.push('\\');
                        }
                        match ch {
                            '&' => rendered.push_str("&amp;"),
                            '<' => rendered.push_str("&lt;"),
                            '>' => rendered.push_str("&gt;"),
                            _ => rendered.push(ch),
                        }
                    }
                }
                (code.clone(), rendered)
            })
            .collect();
        app_log!(
            debug,
            "提示词编译完成：模板 {} 字节，片段 {}，自定义语气语言 {}",
            config.template.len(),
            parts.len(),
            tones.len()
        );
        let history_slots = parts
            .iter()
            .filter(|part| matches!(part, Part::History))
            .count();
        if history_slots == 0 {
            app_log!(
                debug,
                "提示词未包含历史槽：历史不发送，不参与上下文质量标记"
            );
        }
        Ok(Self {
            parts,
            tones,
            template_len: config.template.len(),
            history_slots,
        })
    }

    pub(crate) fn has_history_slot(&self) -> bool {
        self.history_slots > 0
    }

    pub(crate) fn select_history<'a>(&self, history: &'a [Turn], budget: usize) -> &'a [Turn] {
        if !self.has_history_slot() {
            return &[];
        }
        if budget == 0 {
            return history;
        }
        let mut bytes = 0usize;
        let mut kept = 0usize;
        let mut index_bytes = 0usize;
        for turn in history.iter().rev() {
            let mut size = HistoryBytes(0);
            write_history_turn(&mut size, turn, 1);
            let count = kept + 1;
            let candidate = bytes
                .saturating_add(size.0)
                .saturating_add(usize::from(kept > 0));
            // Indices are re-numbered after trimming; account for every extra digit.
            index_bytes += count.ilog10() as usize;
            if candidate
                .saturating_add(index_bytes)
                .saturating_mul(self.history_slots)
                > budget
            {
                break;
            }
            bytes = candidate;
            kept = count;
        }
        &history[history.len() - kept..]
    }

    fn tone(&self, lang: Lang) -> &str {
        let (code, default) = language_data(lang);
        self.tones
            .get(code)
            .or_else(|| self.tones.get(lang.code()))
            .map(String::as_str)
            .unwrap_or(if self.tones.is_empty() { default } else { "" })
    }

    pub(crate) fn render(
        &self,
        text: &str,
        mode: &Mode,
        direction: Direction,
        history: &[Turn],
    ) -> Result<String> {
        let input = match (direction.source, direction.role) {
            (Some(lang), Role::Unknown) => language_data(lang).0,
            (Some(lang), Role::Outgoing) => mode
                .source_name
                .as_deref()
                .unwrap_or_else(|| language_name(lang)),
            (Some(lang), Role::Incoming) => mode
                .target_name
                .as_deref()
                .unwrap_or_else(|| language_name(lang)),
            (None, _) => "the input language",
        };
        let output = match direction.role {
            Role::Outgoing => mode.target_name.as_deref(),
            Role::Incoming => mode.source_name.as_deref(),
            Role::Unknown => mode.fallback_name.as_deref(),
        }
        .unwrap_or_else(|| language_name(direction.target));
        let mut result = String::with_capacity(self.template_len + text.len());
        let mut history_range = None;
        for part in &self.parts {
            match part {
                Part::Literal(text) => result.push_str(text),
                Part::Input => xml(&mut result, input),
                Part::Output => xml(&mut result, output),
                Part::Fallback => xml(
                    &mut result,
                    mode.fallback_name
                        .as_deref()
                        .unwrap_or_else(|| language_name(mode.fallback)),
                ),
                Part::Direction => {
                    xml(&mut result, input);
                    result.push_str(" to ");
                    xml(&mut result, output);
                    result.push_str(" conversation");
                }
                Part::Style => {
                    result.push_str(", Use ");
                    xml(&mut result, &mode.style);
                    result.push_str(" Language Style");
                }
                Part::SourceTone => {
                    if let Some(source) = direction.source {
                        result.push_str(self.tone(source));
                    }
                }
                Part::TargetTone => result.push_str(self.tone(direction.target)),
                Part::History => {
                    if let Some((start, end)) = history_range {
                        result.extend_from_within(start..end);
                    } else {
                        let start = result.len();
                        format_history(&mut result, history);
                        history_range = Some((start, result.len()));
                    }
                }
                Part::Role => result.push_str(direction.role.task()),
                Part::Original => xml(&mut result, text),
            }
        }
        app_log!(
            trace,
            "提示词渲染完成：{} 字节，实际发送历史 {} 轮，历史槽={}，来源语言已知={}，目标={}",
            result.len(),
            if self.has_history_slot() {
                history.len()
            } else {
                0
            },
            history_range.is_some(),
            direction.source.is_some(),
            direction.target.code()
        );
        Ok(result)
    }
}

fn format_history(text: &mut String, history: &[Turn]) {
    for (i, turn) in history.iter().enumerate() {
        if i != 0 {
            text.push('\n');
        }
        write_history_turn(text, turn, i + 1);
    }
}

struct HistoryBytes(usize);

impl std::fmt::Write for HistoryBytes {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.0 = self.0.saturating_add(text.len());
        Ok(())
    }
}

fn write_history_turn(text: &mut impl std::fmt::Write, turn: &Turn, index: usize) {
    let role = turn.direction.history();
    let source = &turn.source_lang;
    let target = &turn.target_lang;
    let _ = write!(
        text,
        "  <dialogue index=\"{index}\" direction=\"{role}\">\n    <original language=\"{source}\">"
    );
    xml(text, &turn.original);
    let _ = write!(text, "</original>\n    <translation language=\"{target}\">");
    xml(text, &turn.translation);
    let _ = text.write_str("</translation>\n  </dialogue>");
}

fn xml(out: &mut impl std::fmt::Write, value: &str) {
    let mut start = 0;
    for (at, c) in value.match_indices(['&', '<', '>']) {
        let _ = out.write_str(&value[start..at]);
        let _ = out.write_str(match c {
            "&" => "&amp;",
            "<" => "&lt;",
            _ => "&gt;",
        });
        start = at + 1;
    }
    let _ = out.write_str(&value[start..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode() -> Mode {
        Mode {
            id: 1,
            name: "test".into(),
            source: Lang::Cmn,
            target: Lang::Eng,
            fallback: Lang::Fra,
            style: "A<&>".into(),
            source_name: Some("中<&>".into()),
            target_name: Some("EN<&>".into()),
            fallback_name: Some("FR<&>".into()),
        }
    }

    #[test]
    fn compiled_prompt_preserves_bytes_and_reuses_history_without_rescanning() {
        let config = PromptConfig {
            template: concat!(
                "{{{original_text}}}|{input_lang}|{output_lang}|{default_lang}|",
                "{dialogue_direction}|{style_instruction}|{direction_role}|",
                "{actual_source_tone}|{actual_target_tone}|{dialogue_history}\n--\n",
                "{dialogue_history}|{original_text}"
            )
            .into(),
            tone_particles: [
                ("zh".into(), vec!["a&<b>|".into(), "x y".into(), "".into()]),
                ("en".into(), vec!["yay?".into()]),
            ]
            .into(),
        };
        let compiled = Compiled::new(&config).unwrap();
        let history = [Turn {
            original: "{original_text}<&>".into(),
            translation: "{{dialogue_history}}<&>".into(),
            direction: Role::Outgoing,
            source_lang: "zh".into(),
            target_lang: "en".into(),
        }];
        let history_xml = concat!(
            "  <dialogue index=\"1\" direction=\"ME→Counterpart\">\n",
            "    <original language=\"zh\">{original_text}&lt;&amp;&gt;</original>\n",
            "    <translation language=\"en\">{{dialogue_history}}&lt;&amp;&gt;</translation>\n",
            "  </dialogue>"
        );
        let mut expected = String::from(concat!(
            "{{input_lang}&lt;&amp;&gt;}|中&lt;&amp;&gt;|EN&lt;&amp;&gt;|",
            "FR&lt;&amp;&gt;|中&lt;&amp;&gt; to EN&lt;&amp;&gt; conversation|",
            ", Use A&lt;&amp;&gt; Language Style|ME to Counterpart|",
            "a\\&amp;&lt;b&gt;\\||x\\ y||yay\\?|"
        ));
        expected.push_str(history_xml);
        expected.push_str("\n--\n");
        expected.push_str(history_xml);
        expected.push_str("|{input_lang}&lt;&amp;&gt;");
        for _ in 0..2 {
            assert_eq!(
                compiled
                    .render(
                        "{input_lang}<&>",
                        &mode(),
                        Direction {
                            source: Some(Lang::Cmn),
                            target: Lang::Eng,
                            role: Role::Outgoing,
                        },
                        &history,
                    )
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn compiled_prompt_preserves_direction_names_and_partial_tone_overrides() {
        let config = PromptConfig {
            template: concat!(
                "{input_lang}|{output_lang}|{default_lang}|{direction_role}|",
                "{actual_source_tone}|{actual_target_tone}|",
                "{dialogue_history}{dialogue_history}|{original_text}"
            )
            .into(),
            tone_particles: [("unused".into(), vec!["ignored".into()])].into(),
        };
        let compiled = Compiled::new(&config).unwrap();
        for (source, target, role, expected) in [
            (
                Some(Lang::Eng),
                Lang::Cmn,
                Role::Incoming,
                "EN&lt;&amp;&gt;|中&lt;&amp;&gt;|FR&lt;&amp;&gt;|Counterpart to ME||||text",
            ),
            (
                Some(Lang::Deu),
                Lang::Fra,
                Role::Unknown,
                "de|FR&lt;&amp;&gt;|FR&lt;&amp;&gt;|Unknown||||text",
            ),
            (
                None,
                Lang::Fra,
                Role::Unknown,
                "the input language|FR&lt;&amp;&gt;|FR&lt;&amp;&gt;|Unknown||||text",
            ),
        ] {
            assert_eq!(
                compiled
                    .render(
                        "text",
                        &mode(),
                        Direction {
                            source,
                            target,
                            role
                        },
                        &[]
                    )
                    .unwrap(),
                expected
            );
        }
        let default = Compiled::new(&PromptConfig::default()).unwrap();
        assert_eq!(default.tone(Lang::Eng), language_data(Lang::Eng).1);
        let mut config = config;
        config.tone_particles.clear();
        config
            .tone_particles
            .insert(Lang::Eng.code().into(), vec!["alias".into()]);
        assert_eq!(Compiled::new(&config).unwrap().tone(Lang::Eng), "alias");
        config
            .tone_particles
            .insert("en".into(), vec!["canonical".into()]);
        assert_eq!(Compiled::new(&config).unwrap().tone(Lang::Eng), "canonical");
        config.tone_particles.insert("en".into(), Vec::new());
        assert_eq!(Compiled::new(&config).unwrap().tone(Lang::Eng), "");
    }

    #[test]
    fn history_budget_counts_rendered_utf8_escaping_slots_and_indices() -> Result<()> {
        let config = PromptConfig {
            template: "{dialogue_history}|{dialogue_history}|{original_text}".into(),
            ..PromptConfig::default()
        };
        let compiled = Compiled::new(&config)?;
        let history: Vec<Turn> = (0..12)
            .map(|index| Turn {
                original: format!("历史{index}<&>"),
                translation: format!("answer {index} &"),
                direction: Role::Outgoing,
                source_lang: "zh".into(),
                target_lang: "en".into(),
            })
            .collect();
        let mut rendered = String::new();
        format_history(&mut rendered, &history);
        assert_eq!(
            compiled.select_history(&history, rendered.len() * 2).len(),
            12
        );
        assert_eq!(
            compiled
                .select_history(&history, rendered.len() * 2 - 1)
                .len(),
            11
        );
        let mut latest = String::new();
        format_history(&mut latest, &history[11..]);
        let selected = compiled.select_history(&history, latest.len() * 2);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].original, "历史11<&>");
        assert!(
            compiled
                .select_history(&history, latest.len() * 2 - 1)
                .is_empty()
        );
        assert_eq!(compiled.select_history(&history, 0).len(), 12);
        let missing = Compiled::new(&PromptConfig {
            template: "{{dialogue_history}}:{original_text}".into(),
            ..PromptConfig::default()
        })?;
        assert!(!missing.has_history_slot());
        assert!(missing.select_history(&history, 0).is_empty());
        Ok(())
    }

    #[test]
    fn compiled_prompt_rejects_invalid_templates() {
        for template in [
            "{original_text",
            "original_text}",
            "{unknown}{original_text}",
            "{{original_text}}",
        ] {
            let config = PromptConfig {
                template: template.into(),
                ..PromptConfig::default()
            };
            assert!(Compiled::new(&config).is_err());
        }
    }
}
