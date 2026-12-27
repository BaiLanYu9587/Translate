use anyhow::{Result, ensure};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use serde_yaml::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock},
};
use whatlang::{Lang, Script};

#[derive(Clone, Debug, Default)]
pub(crate) struct Settings {
    policy: Option<Arc<Policy>>,
}

#[derive(Clone, Debug)]
struct Policy {
    detection: Detection,
    quality: Quality,
    short_text_threshold: usize,
    confidence: f64,
    features: Vec<Feature>,
    groups: Vec<(String, Group)>,
    pairs: BTreeMap<String, Pair>,
    symbols: Regex,
    illegal: Option<Regex>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct Detection {
    ambiguity_factor: f64,
    hint_bias: f64,
    prob_weight: f64,
    feature_weight: f64,
    short_text_prob_weight: f64,
    short_text_feature_weight: f64,
    min_char_threshold: usize,
    short_text_confidence_threshold: f64,
}

impl Default for Detection {
    fn default() -> Self {
        Self {
            ambiguity_factor: 1.4,
            hint_bias: 0.2,
            prob_weight: 0.7,
            feature_weight: 0.3,
            short_text_prob_weight: 0.4,
            short_text_feature_weight: 0.6,
            min_char_threshold: 10,
            short_text_confidence_threshold: 0.5,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct Quality {
    similarity_short_text_threshold: usize,
    similarity_ngram_size: usize,
    similarity_fallback_ngram_size: usize,
    cross_lang_high_similarity_threshold: f64,
    context_aware_similarity_threshold: f64,
    min_translation_length_diff: usize,
    effort_score_threshold: f64,
    quality_score_thresholds: ScoreThresholds,
    quality_issue_count_thresholds: IssueThresholds,
    word_repetition_min_words: usize,
    word_repetition_ratio_threshold: f64,
    word_repetition_min_count: usize,
    repetition_ngram_sizes: Vec<usize>,
    source_char_ratio_threshold: f64,
    non_target_char_ratio_threshold: f64,
    penalties: Penalties,
}

const DEFAULT_NON_TARGET_RATIO: f64 = 0.2;

impl Default for Quality {
    fn default() -> Self {
        Self {
            similarity_short_text_threshold: 100,
            similarity_ngram_size: 3,
            similarity_fallback_ngram_size: 2,
            cross_lang_high_similarity_threshold: 0.7,
            context_aware_similarity_threshold: 0.8,
            min_translation_length_diff: 5,
            effort_score_threshold: 0.5,
            quality_score_thresholds: ScoreThresholds::default(),
            quality_issue_count_thresholds: IssueThresholds::default(),
            word_repetition_min_words: 10,
            word_repetition_ratio_threshold: 0.3,
            word_repetition_min_count: 3,
            repetition_ngram_sizes: vec![3, 4, 5],
            source_char_ratio_threshold: 0.05,
            non_target_char_ratio_threshold: DEFAULT_NON_TARGET_RATIO,
            penalties: Penalties::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct ScoreThresholds {
    average: f64,
}
impl Default for ScoreThresholds {
    fn default() -> Self {
        Self { average: 0.85 }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct IssueThresholds {
    average: usize,
}
impl Default for IssueThresholds {
    fn default() -> Self {
        Self { average: 1 }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct Penalties {
    invalid_tags: f64,
    length_mismatch: f64,
    repetition: f64,
    residue: f64,
}
impl Default for Penalties {
    fn default() -> Self {
        Self {
            invalid_tags: 0.1,
            length_mismatch: 0.6,
            repetition: 0.5,
            residue: 0.4,
        }
    }
}

#[derive(Clone, Debug)]
struct Feature {
    lang: Lang,
    main: Regex,
    exclusive: Vec<Regex>,
}
impl Feature {
    fn matches(&self, text: &str) -> bool {
        self.main.is_match(text) && !self.exclusive.iter().any(|r| r.is_match(text))
    }
    fn coverage(&self, text: &str, len: usize) -> f64 {
        if len == 0 || !self.matches(text) {
            return 0.0;
        }
        self.main
            .find_iter(text)
            .map(|m| m.as_str().chars().count())
            .sum::<usize>() as f64
            / len as f64
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
struct Group {
    languages: Vec<String>,
    tokenization_strategy: String,
}
impl Default for Group {
    fn default() -> Self {
        Self {
            languages: Vec::new(),
            tokenization_strategy: "space".into(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Pair {
    min_char_ratio: Option<f64>,
    max_char_ratio: Option<f64>,
    allow_source_residue: Option<bool>,
    allow_short_text_mismatch: Option<bool>,
    skip_source_detection: Option<bool>,
}
impl Pair {
    fn overlay(&mut self, other: &Self) {
        if other.min_char_ratio.is_some() {
            self.min_char_ratio = other.min_char_ratio;
        }
        if other.max_char_ratio.is_some() {
            self.max_char_ratio = other.max_char_ratio;
        }
        if other.allow_source_residue.is_some() {
            self.allow_source_residue = other.allow_source_residue;
        }
        if other.allow_short_text_mismatch.is_some() {
            self.allow_short_text_mismatch = other.allow_short_text_mismatch;
        }
        if other.skip_source_detection.is_some() {
            self.skip_source_detection = other.skip_source_detection;
        }
    }
}

fn decode<T: serde::de::DeserializeOwned + Default>(root: &Value, key: &str) -> Result<T> {
    match root.get(key) {
        None => Ok(T::default()),
        Some(value) => serde_yaml::from_value(value.clone())
            .map_err(|_| anyhow::anyhow!("配置项 {key} 格式无效")),
    }
}
fn compile(pattern: &str) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(2 * 1024 * 1024)
        .build()
        .map_err(|_| anyhow::anyhow!("语言或质量配置包含无效或不支持的正则表达式"))
}
fn unit(value: f64) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}
fn mapping<'a>(root: &'a Value, key: &str) -> Result<Option<&'a serde_yaml::Mapping>> {
    root.get(key)
        .map(|v| {
            v.as_mapping()
                .ok_or_else(|| anyhow::anyhow!("配置项 {key} 必须是映射"))
        })
        .transpose()
}

// Legacy poor bounds are validated at load time; only average controls acceptance.
fn legacy_poor<'a>(quality: &'a Value, key: &str) -> Result<Option<&'a Value>> {
    let Some(bounds) = mapping(quality, key)? else {
        return Ok(None);
    };
    ensure!(
        bounds
            .keys()
            .all(|k| matches!(k.as_str(), Some("average" | "poor"))),
        "{key} 仅支持 average 和 poor"
    );
    Ok(bounds.get("poor"))
}

impl Settings {
    pub(crate) fn from_yaml(main: &Value, modes: &Value) -> Result<Self> {
        ensure!(
            main.is_mapping() && modes.is_mapping(),
            "语言和质量配置必须是映射"
        );
        let mut policy = Policy::default();
        policy.detection = decode(main, "language_detection")?;
        policy.quality = decode(main, "translation_quality")?;
        if let Some(quality) = main.get("translation_quality") {
            if let Some(poor) = legacy_poor(quality, "quality_score_thresholds")? {
                let average = policy.quality.quality_score_thresholds.average;
                ensure!(
                    poor.as_f64().is_some_and(|v| unit(v) && v <= average),
                    "quality_score_thresholds.poor 必须在 0 到 1 之间且不大于 average"
                );
            }
            if let Some(poor) = legacy_poor(quality, "quality_issue_count_thresholds")? {
                let average = policy.quality.quality_issue_count_thresholds.average;
                ensure!(
                    poor.as_u64()
                        .and_then(|v| usize::try_from(v).ok())
                        .is_some_and(|v| v > 0 && v >= average),
                    "quality_issue_count_thresholds.poor 必须是正整数且不小于 average"
                );
            }
        }
        if let Some(v) = main.get("short_text_threshold") {
            policy.short_text_threshold = v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| anyhow::anyhow!("short_text_threshold 必须是非负整数"))?;
        }
        if let Some(v) = main.get("lang_detection_threshold") {
            policy.confidence = v
                .as_f64()
                .ok_or_else(|| anyhow::anyhow!("lang_detection_threshold 必须是数值"))?;
        }
        if let Some(v) = main.get("common_symbols") {
            policy.symbols = compile(
                v.as_str()
                    .ok_or_else(|| anyhow::anyhow!("common_symbols 必须是正则字符串"))?,
            )?;
        }
        if let Some(pattern) = main.get("illegal_chars") {
            let pattern = pattern
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("illegal_chars 必须是正则字符串"))?;
            policy.illegal = (!pattern.is_empty())
                .then(|| compile(pattern))
                .transpose()?;
        }
        if let Some(features) = mapping(modes, "language_features")? {
            for (code, value) in features {
                let code = code
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("语言特征键必须是语言代码"))?;
                let feature = value
                    .as_mapping()
                    .ok_or_else(|| anyhow::anyhow!("语言特征必须是映射"))?;
                let mut main_pattern = None;
                if let Some(pattern) = feature.get("pattern") {
                    let pattern = pattern
                        .as_str()
                        .ok_or_else(|| anyhow::anyhow!("语言 pattern 必须是字符串"))?;
                    if !pattern.trim().is_empty() {
                        main_pattern = Some(compile(pattern.trim())?);
                    }
                }
                let mut exclusive = Vec::new();
                if let Some(patterns) = feature.get("exclusive") {
                    for pattern in patterns
                        .as_sequence()
                        .ok_or_else(|| anyhow::anyhow!("语言 exclusive 必须是列表"))?
                    {
                        let pattern = pattern
                            .as_str()
                            .ok_or_else(|| anyhow::anyhow!("语言排除模式必须是字符串"))?;
                        if !pattern.trim().is_empty() {
                            exclusive.push(compile(pattern.trim())?);
                        }
                    }
                }
                if let Some(lang) = language(code) {
                    policy.features.retain(|f| f.lang != lang);
                    if let Some(main) = main_pattern {
                        policy.features.push(Feature {
                            lang,
                            main,
                            exclusive,
                        });
                    }
                }
            }
        }
        if let Some(groups) = mapping(modes, "special_language_groups")? {
            policy.groups.clear();
            for (name, value) in groups {
                let name = name
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("语言组名称必须是字符串"))?;
                let group: Group = serde_yaml::from_value(value.clone())
                    .map_err(|_| anyhow::anyhow!("语言组格式无效"))?;
                ensure!(
                    matches!(group.tokenization_strategy.as_str(), "char" | "space"),
                    "分词策略必须是 char 或 space"
                );
                policy.groups.push((name.to_owned(), group));
            }
        }
        if let Some(pairs) = mapping(modes, "special_language_pairs")? {
            for (name, value) in pairs {
                let name = name
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("语言对名称必须是字符串"))?;
                ensure!(name.contains('-'), "语言对必须包含分隔符");
                let pair: Pair = serde_yaml::from_value(value.clone())
                    .map_err(|_| anyhow::anyhow!("语言对规则格式无效"))?;
                policy.pairs.entry(name.into()).or_default().overlay(&pair);
            }
        }
        policy.validate()?;
        app_log!(
            debug,
            "语言质量策略编译完成：特征 {}，语言组 {}，语言对规则 {}，输出清洗={}",
            policy.features.len(),
            policy.groups.len(),
            policy.pairs.len(),
            policy.illegal.is_some()
        );
        Ok(Self {
            policy: Some(Arc::new(policy)),
        })
    }

    fn policy(&self) -> &Policy {
        static DEFAULT: LazyLock<Policy> = LazyLock::new(Policy::default);
        self.policy.as_deref().unwrap_or(&DEFAULT)
    }

    pub(crate) fn detect(&self, text: &str, source: Lang) -> Option<Lang> {
        self.detect_with_hint(text, Some(source))
    }

    pub(crate) fn detect_without_hint(&self, text: &str) -> Option<Lang> {
        self.detect_with_hint(text, None)
    }

    pub(crate) fn skip_source_detection(&self, source: Lang, target: Lang) -> bool {
        self.policy()
            .rule(Some(source), target)
            .skip_source_detection
            == Some(true)
    }

    fn detect_with_hint(&self, text: &str, source: Option<Lang>) -> Option<Lang> {
        let text = without_chat_suffix(text.trim());
        if !text.chars().any(char::is_alphabetic) {
            app_log!(trace, "语言检测无结果：类别=无字母文字");
            return None;
        }
        let p = self.policy();
        let len = text.chars().count();
        let short = len <= p.short_text_threshold;
        let threshold = if short {
            p.detection.short_text_confidence_threshold
        } else {
            p.confidence
        };
        // Han alone is not evidence for Japanese, including short shared words such as 希望.
        // A single kana/Hangul character is weak mixed-script evidence: do not let it
        // override a clearly Han-dominant Chinese input.
        let (han, kana, hangul) = text.chars().fold((0, 0, 0), |(han, kana, hangul), c| {
            (
                han + usize::from(matches!(
                    c,
                    '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{20000}'..='\u{323af}'
                )),
                kana + usize::from(matches!(c, '\u{3040}'..='\u{30ff}' | '\u{ff66}'..='\u{ff9f}')),
                hangul
                    + usize::from(matches!(
                        c,
                        '\u{1100}'..='\u{11ff}' | '\u{3130}'..='\u{318f}' | '\u{ac00}'..='\u{d7af}'
                    )),
            )
        });
        let script = if han >= 2 && kana + hangul == 1 {
            Some(Lang::Cmn)
        } else if kana > 0 {
            Some(Lang::Jpn)
        } else if hangul > 0 {
            Some(Lang::Kor)
        } else if han > 0 {
            Some(Lang::Cmn)
        } else {
            None
        };
        if let Some(lang) = script {
            let feature = p.features.iter().find(|f| f.lang == lang);
            let mixed_han = lang == Lang::Cmn && han > 0 && kana + hangul > 0;
            if mixed_han || feature.is_none_or(|f| f.matches(text)) {
                app_log!(trace, "语言检测采用文字体系证据：语言={}", lang.code());
                return Some(lang);
            }
        }
        if let Some(lang) = short_language(text) {
            app_log!(trace, "语言检测采用短文本词汇证据：语言={}", lang.code());
            return Some(lang);
        }
        let d = &p.detection;
        let main = (len >= d.min_char_threshold)
            .then(|| whatlang::detect(text))
            .flatten();
        // Reliable evidence always wins, regardless of the current mode's hint bias.
        if let Some(info) = main
            .as_ref()
            .filter(|i| i.is_reliable() && i.confidence() >= threshold)
        {
            app_log!(
                trace,
                "语言检测采用可靠统计证据：语言={}，置信度={:.3}，阈值={:.3}",
                info.lang().code(),
                info.confidence(),
                threshold
            );
            return Some(info.lang());
        }
        let (prob_weight, feature_weight) = if short {
            (
                d.short_text_prob_weight,
                d.short_text_feature_weight.min(0.7),
            )
        } else {
            (d.prob_weight, d.feature_weight)
        };
        let dominant_script = main
            .as_ref()
            .map(|info| info.script())
            .or_else(|| whatlang::detect_script(text));
        let mut scores: Vec<(Lang, f64)> = p
            .features
            .iter()
            .filter(|f| dominant_script.is_none_or(|script| script.langs().contains(&f.lang)))
            .filter_map(|f| {
                let coverage = f.coverage(text, len);
                (coverage > 0.0).then_some((f.lang, coverage * feature_weight))
            })
            .collect();
        if let Some(info) = main.as_ref() {
            let conflict = p
                .features
                .iter()
                .find(|f| f.lang == info.lang())
                .is_some_and(|f| !f.matches(text))
                && !scores.is_empty();
            let score = info.confidence() * prob_weight * if conflict { 0.05 } else { 1.0 };
            if let Some(entry) = scores.iter_mut().find(|(lang, _)| *lang == info.lang()) {
                entry.1 += score;
            } else {
                scores.push((info.lang(), score));
            }
        }
        if scores.len() > 1 {
            // Shared Latin alphabets are features, not enough to invent a language.
            let best = scores.iter().map(|(_, s)| *s).fold(0.0_f64, f64::max);
            if scores
                .iter()
                .filter(|(_, s)| (*s - best).abs() < 0.01)
                .count()
                > 1
            {
                app_log!(
                    trace,
                    "语言检测无结果：类别=候选分数并列，候选数={}",
                    scores.len()
                );
                return None;
            }
        }
        // A hint may resolve uncertainty but cannot create evidence for a language.
        if let Some(source) = source
            && let Some(entry) = scores.iter_mut().find(|(lang, _)| *lang == source)
        {
            entry.1 = (entry.1 + d.hint_bias).min(1.0);
        }
        scores.sort_by(|a, b| b.1.total_cmp(&a.1));
        let Some(&(lang, score)) = scores.first() else {
            app_log!(trace, "语言检测无结果：类别=无候选证据");
            return None;
        };
        let unambiguous = scores
            .get(1)
            .is_none_or(|(_, second)| *second == 0.0 || score / second >= d.ambiguity_factor);
        app_log!(
            trace,
            "语言检测加权决策：候选={}，分数={:.3}，阈值={:.3}，无歧义={}，短文本={}，接受={}",
            lang.code(),
            score,
            threshold,
            unambiguous,
            short,
            score >= threshold && unambiguous
        );
        (score >= threshold && unambiguous).then_some(lang)
    }

    pub(crate) fn clean_output<'a>(&self, output: &'a str) -> std::borrow::Cow<'a, str> {
        let illegal = &self.policy().illegal;
        let cleaned = illegal
            .as_ref()
            .map_or_else(|| output.into(), |pattern| pattern.replace_all(output, ""));
        app_log!(
            trace,
            "输出清洗完成：规则启用={}，已修改={}，输入 {} 字节，输出 {} 字节",
            illegal.is_some(),
            matches!(cleaned, std::borrow::Cow::Owned(_)),
            output.len(),
            cleaned.len()
        );
        cleaned
    }

    pub(crate) fn assess(
        &self,
        source: &str,
        output: &str,
        from: Option<Lang>,
        to: Lang,
        has_context: bool,
    ) -> Result<()> {
        let result = self.assess_output(source, output, from, to, has_context);
        if let Err(error) = &result {
            // This helper only returns fixed quality categories, never session content.
            app_log!(debug, "质量检查拒绝：{error}");
        }
        result
    }

    fn assess_output(
        &self,
        source: &str,
        output: &str,
        from: Option<Lang>,
        to: Lang,
        has_context: bool,
    ) -> Result<()> {
        let source = source.trim();
        let output = output.trim();
        ensure!(
            !source.is_empty() && !output.is_empty() && !output.contains('\0'),
            "返回空文本或非法字符"
        );
        ensure!(
            !output.trim_end_matches('.').eq_ignore_ascii_case(
                "Language detection error, please specify input language explicitly"
            ),
            "翻译服务无法识别原文语言"
        );
        let invariant = source == output && invariant_identifier(source);
        if invariant {
            app_log!(debug, "质量检查接受不变标识文本：无需翻译");
            return Ok(());
        }
        ensure!(source != output || from == Some(to), "译文重复了原文");
        let p = self.policy();
        let q = &p.quality;
        let rule = p.rule(from, to);
        let source_group = from.and_then(|l| p.group(l));
        let target_group = p.group(to);
        let same_group = source_group.is_some() && source_group == target_group;
        let source_len = source.chars().count();
        let output_len = output.chars().count();
        let mut score = 1.0;
        let mut issues = Vec::new();
        if invalid_tags().is_match(output) {
            issues.push("无效标签");
            score *= q.penalties.invalid_tags;
        }
        // Keep the full output for length, similarity and repetition checks.
        let evidence = language_evidence(output, to);
        let evidence = evidence.as_ref();
        ensure!(
            !source.chars().any(char::is_alphabetic) || evidence.chars().any(char::is_alphabetic),
            "译文缺少文字"
        );
        if let Some(script) = whatlang::detect_script(evidence) {
            ensure!(
                script.langs().contains(&to) || script == Script::Mandarin && to == Lang::Jpn,
                "译文不是目标文字"
            );
            if evidence.chars().count() >= 24
                && let Some(info) = whatlang::detect(evidence).filter(|i| i.is_reliable())
            {
                ensure!(
                    info.lang() == to || script == Script::Mandarin && to == Lang::Jpn,
                    "译文疑似不是目标语言"
                );
            }
        }
        let similarity_threshold = if has_context {
            q.context_aware_similarity_threshold
        } else {
            q.cross_lang_high_similarity_threshold
        };
        if p.similarity_exceeds(source, output, similarity_threshold)
            && (from.is_some_and(|l| l != to)
                && source_len.abs_diff(output_len) < q.min_translation_length_diff
                || p.effort(source, output, from, to, source_len.abs_diff(output_len))
                    < q.effort_score_threshold)
        {
            issues.push("相似度过高或翻译工作量不足");
            score *= 0.7;
        }
        let alphabetic = evidence.chars().filter(|c| c.is_alphabetic()).count();
        if alphabetic > 0
            && let Some(feature) = p.features.iter().find(|feature| feature.lang == to)
        {
            let target_chars = feature
                .main
                .find_iter(evidence)
                .map(|m| m.as_str().chars().filter(|c| c.is_alphabetic()).count())
                .sum::<usize>()
                + if to == Lang::Jpn {
                    evidence
                        .chars()
                        .filter(|c| {
                            matches!(
                                *c,
                                '\u{3400}'..='\u{4dbf}'
                                    | '\u{4e00}'..='\u{9fff}'
                                    | '\u{20000}'..='\u{323af}'
                            )
                        })
                        .count()
                } else {
                    0
                };
            let source_chars = from
                .and_then(|lang| p.features.iter().find(|feature| feature.lang == lang))
                .map_or(0, |feature| {
                    feature
                        .main
                        .find_iter(evidence)
                        .map(|m| m.as_str().chars().filter(|c| c.is_alphabetic()).count())
                        .sum()
                });
            let non_target_ratio =
                alphabetic.saturating_sub(target_chars.saturating_add(source_chars)) as f64
                    / alphabetic as f64;
            ensure!(
                non_target_ratio <= q.non_target_char_ratio_threshold
                    || (q.non_target_char_ratio_threshold >= DEFAULT_NON_TARGET_RATIO
                        && target_chars > alphabetic / 2
                        && matches!(to, Lang::Cmn | Lang::Kor | Lang::Jpn)
                        && evidence.bytes().any(|b| b.is_ascii_alphabetic())),
                "译文包含过多非目标文字"
            );
        }
        let ratio = output_len as f64 / source_len as f64;
        if !(rule.allow_short_text_mismatch == Some(true) && source_len <= p.short_text_threshold)
            && (rule.min_char_ratio.is_some_and(|min| ratio < min)
                || rule.max_char_ratio.is_some_and(|max| ratio > max))
        {
            issues.push("长度比例异常");
            score *= q.penalties.length_mismatch;
        }
        if p.repetition(output, to) {
            issues.push("内容重复");
            score *= q.penalties.repetition;
        }
        if let Some(lang) = from.filter(|l| *l != to) {
            if !same_group && rule.allow_source_residue != Some(true) {
                if let Some(feature) = p.features.iter().find(|f| f.lang == lang) {
                    // Shared alphabets cannot distinguish residue (e.g. English from French).
                    let target = p.features.iter().find(|f| f.lang == to);
                    let residue: usize = if feature.matches(evidence) {
                        feature
                            .main
                            .find_iter(evidence)
                            .filter(|m| target.is_none_or(|t| !t.main.is_match(m.as_str())))
                            .map(|m| m.as_str().chars().count())
                            .sum()
                    } else {
                        0
                    };
                    if residue > 0
                        && residue as f64 / output_len as f64 > q.source_char_ratio_threshold
                    {
                        issues.push("源语言残留");
                        score *= q.penalties.residue;
                    }
                }
            }
        }
        let (score_min, issue_limit) = if self.policy.is_some() {
            (
                q.quality_score_thresholds.average,
                q.quality_issue_count_thresholds.average,
            )
        } else {
            (0.65, 3)
        };
        app_log!(
            debug,
            "质量评分完成：分数={:.3}，最低={:.3}，问题数={}，问题上限={}，长度比={:.3}，上下文={}，接受={}",
            score,
            score_min,
            issues.len(),
            issue_limit,
            ratio,
            has_context,
            score >= score_min && issues.len() < issue_limit
        );
        if !issues.is_empty() {
            app_log!(debug, "质量问题类别：{:?}", issues);
        }
        ensure!(
            score >= score_min && issues.len() < issue_limit,
            "翻译质量不合格：{}",
            issues.join("、")
        );
        Ok(())
    }
}

impl Default for Policy {
    fn default() -> Self {
        let features = [
            (
                Lang::Cmn,
                r"[\p{Han}]",
                r"[\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (Lang::Jpn, r"[\p{Hiragana}\p{Katakana}ｦ-ﾟ]", r"[\p{Hangul}]"),
            (Lang::Kor, r"[\p{Hangul}]", r"[\p{Hiragana}\p{Katakana}]"),
            (
                Lang::Eng,
                r"[A-Za-z]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Fra,
                r"[A-Za-zÀ-ÿ]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Deu,
                r"[A-Za-zÄäÖöÜüß]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Spa,
                r"[A-Za-zÁáÉéÍíÓóÚúÜüÑñ]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Por,
                r"[A-Za-zÁáÂâÃãÀàÇçÉéÊêÍíÓóÔôÕõÚú]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Ita,
                r"[A-Za-zÀàÈèÉéÌìÍíÒòÓóÙùÚú]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Vie,
                r"[A-Za-zÀ-ỹ]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Rus,
                r"[\p{Cyrillic}]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Ara,
                r"[\p{Arabic}]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Tha,
                r"[\p{Thai}]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
            (
                Lang::Khm,
                r"[\p{Khmer}]",
                r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}]",
            ),
        ]
        .into_iter()
        .map(|(lang, main, exclusive)| Feature {
            lang,
            main: compile(main).expect("static pattern"),
            exclusive: vec![compile(exclusive).expect("static pattern")],
        })
        .collect();
        let groups = [
            ("cjk", "zh ja ko", "char"),
            ("latin", "en es fi sv de nl da pt no vi it fr", "space"),
            ("indic", "ml mr ta te bn gu kn hi pa", "space"),
            ("semitic", "he am ti mt ar", "char"),
            ("southeast_asian", "vi th lo km my id ms tl", "char"),
        ]
        .into_iter()
        .map(|(name, languages, strategy)| {
            (
                name.into(),
                Group {
                    languages: languages.split_whitespace().map(str::to_owned).collect(),
                    tokenization_strategy: strategy.into(),
                },
            )
        })
        .collect();
        let mut pairs = BTreeMap::new();
        pairs.insert(
            "*-*".into(),
            Pair {
                min_char_ratio: Some(0.2),
                max_char_ratio: Some(5.0),
                ..Pair::default()
            },
        );
        for code in ["ko", "ja"] {
            pairs.insert(
                format!("zh-{code}"),
                Pair {
                    min_char_ratio: Some(0.3),
                    max_char_ratio: Some(3.0),
                    allow_source_residue: Some(true),
                    skip_source_detection: Some(true),
                    ..Pair::default()
                },
            );
        }
        for code in [
            "en", "vi", "fr", "de", "es", "ru", "pt", "ar", "it", "th", "km",
        ] {
            pairs.insert(
                format!("zh-{code}"),
                Pair {
                    min_char_ratio: Some(0.15),
                    max_char_ratio: Some(5.0),
                    allow_short_text_mismatch: Some(true),
                    ..Pair::default()
                },
            );
        }
        for a in ["cjk", "latin", "slavic", "indic", "semitic"] {
            for b in ["cjk", "latin", "slavic", "indic", "semitic"] {
                if a != b {
                    pairs.insert(
                        format!("{a}-{b}"),
                        Pair {
                            min_char_ratio: Some(if a == "cjk" || b == "cjk" { 0.15 } else { 0.1 }),
                            max_char_ratio: Some(5.0),
                            allow_short_text_mismatch: Some(a == "cjk" || b == "cjk"),
                            ..Pair::default()
                        },
                    );
                }
            }
        }
        Self {
            detection: Detection::default(),
            quality: Quality::default(),
            short_text_threshold: 10,
            confidence: 0.9,
            features,
            groups,
            pairs,
            symbols: compile(r"[\p{P}\p{S}]").expect("static pattern"),
            illegal: None,
        }
    }
}

impl Policy {
    fn validate(&self) -> Result<()> {
        let d = &self.detection;
        let q = &self.quality;
        ensure!(
            [
                self.confidence,
                d.hint_bias,
                d.prob_weight,
                d.feature_weight,
                d.short_text_prob_weight,
                d.short_text_feature_weight,
                d.short_text_confidence_threshold,
                q.cross_lang_high_similarity_threshold,
                q.context_aware_similarity_threshold,
                q.effort_score_threshold,
                q.word_repetition_ratio_threshold,
                q.source_char_ratio_threshold,
                q.non_target_char_ratio_threshold,
                q.quality_score_thresholds.average,
                q.penalties.invalid_tags,
                q.penalties.length_mismatch,
                q.penalties.repetition,
                q.penalties.residue
            ]
            .into_iter()
            .all(unit),
            "置信度、质量阈值和惩罚系数必须在 0 到 1 之间"
        );
        ensure!(
            d.ambiguity_factor.is_finite()
                && d.ambiguity_factor >= 1.0
                && d.prob_weight + d.feature_weight > 0.0
                && d.short_text_prob_weight + d.short_text_feature_weight > 0.0,
            "语言检测权重或歧义因子无效"
        );
        ensure!(
            q.similarity_ngram_size > 0
                && q.similarity_fallback_ngram_size > 0
                && !q.repetition_ngram_sizes.is_empty()
                && q.repetition_ngram_sizes.iter().all(|n| *n > 0)
                && q.word_repetition_min_count >= 2,
            "n-gram 大小和重复次数必须是有效正整数"
        );
        ensure!(
            q.quality_issue_count_thresholds.average > 0,
            "质量问题数量阈值必须大于 0"
        );
        for pair in self.pairs.values() {
            ensure!(
                pair.min_char_ratio
                    .is_none_or(|v| v.is_finite() && v >= 0.0)
                    && pair.max_char_ratio.is_none_or(|v| v.is_finite() && v > 0.0),
                "语言对长度比例无效"
            );
        }
        // Validate merged rules too: a partial override can invert inherited bounds.
        for pair in self.pairs.values() {
            let mut merged = self.pairs.get("*-*").cloned().unwrap_or_default();
            merged.overlay(pair);
            ensure!(
                !matches!((merged.min_char_ratio, merged.max_char_ratio), (Some(a), Some(b)) if a > b),
                "语言对最小比例不得超过最大比例"
            );
        }
        Ok(())
    }

    fn group(&self, lang: Lang) -> Option<&str> {
        self.groups
            .iter()
            .find(|(_, group)| {
                group
                    .languages
                    .iter()
                    .any(|code| language(code) == Some(lang))
            })
            .map(|(name, _)| name.as_str())
    }
    fn rule(&self, source: Option<Lang>, target: Lang) -> Pair {
        let mut rule = self.pairs.get("*-*").cloned().unwrap_or_default();
        let Some(source) = source else {
            return rule;
        };
        let s = code(source);
        let t = code(target);
        let sg = self.group(source);
        let tg = self.group(target);
        let candidates = [
            (Some(s), Some(t)),
            (Some(t), Some(s)),
            (sg, tg),
            (tg, sg),
            (Some(s), Some("*")),
            (Some("*"), Some(t)),
            (sg, Some("*")),
            (Some("*"), tg),
        ];
        let mut key = String::new();
        if let Some(specific) = candidates.into_iter().find_map(|(left, right)| {
            let (left, right) = left.zip(right)?;
            key.clear();
            key.push_str(left);
            key.push('-');
            key.push_str(right);
            self.pairs.get(&key)
        }) {
            rule.overlay(specific);
        }
        rule
    }
    fn clean(&self, text: &str) -> Vec<char> {
        let mut words = text.split_whitespace();
        let first = words.next().unwrap_or("");
        let normalized = if first == text {
            std::borrow::Cow::Borrowed(text)
        } else {
            let mut normalized = String::with_capacity(text.len());
            normalized.push_str(first);
            for word in words {
                normalized.push(' ');
                normalized.push_str(word);
            }
            std::borrow::Cow::Owned(normalized)
        };
        let cleaned = self.symbols.replace_all(&normalized, "");
        if cleaned.is_ascii() {
            cleaned
                .bytes()
                .map(|b| b.to_ascii_lowercase() as char)
                .collect()
        } else {
            // String lowercasing preserves contextual Unicode mappings such as final sigma.
            cleaned.to_lowercase().chars().collect()
        }
    }
    fn similarity_exceeds(&self, a: &str, b: &str, threshold: f64) -> bool {
        if threshold >= 1.0 {
            return false;
        }
        let a = self.clean(a);
        let b = self.clean(b);
        if a.is_empty() || b.is_empty() {
            return false;
        }
        if a == b {
            return true;
        }
        if a.len() < self.quality.similarity_short_text_threshold
            && b.len() < self.quality.similarity_short_text_threshold
        {
            // RapidFuzz ratio is normalized Indel similarity, i.e. twice the LCS length.
            let (long, short) = if a.len() >= b.len() {
                (&a, &b)
            } else {
                (&b, &a)
            };
            let total = (a.len() + b.len()) as f64;
            if 2.0 * short.len() as f64 / total <= threshold {
                return false;
            }
            let mut row = vec![0; short.len() + 1];
            for (i, x) in long.iter().enumerate() {
                let mut diagonal = 0;
                for (j, y) in short.iter().enumerate() {
                    let previous = row[j + 1];
                    row[j + 1] = if x == y {
                        diagonal + 1
                    } else {
                        row[j].max(previous)
                    };
                    diagonal = previous;
                }
                // Each remaining character can increase the LCS by at most one.
                let upper = short.len().min(row[short.len()] + long.len() - i - 1);
                if 2.0 * upper as f64 / total <= threshold {
                    return false;
                }
            }
            return 2.0 * row[short.len()] as f64 / total > threshold;
        }
        let mut n = self.quality.similarity_ngram_size;
        if a.len() < n || b.len() < n {
            n = self.quality.similarity_fallback_ngram_size;
        }
        if a.len() < n || b.len() < n {
            return false;
        }
        let a: HashSet<&[char]> = a.windows(n).collect();
        let b: HashSet<&[char]> = b.windows(n).collect();
        if a.len().min(b.len()) as f64 / a.len().max(b.len()) as f64 <= threshold {
            return false;
        }
        let intersection = a.intersection(&b).count();
        intersection as f64 / (a.len() + b.len() - intersection) as f64 > threshold
    }
    fn effort(&self, a: &str, b: &str, from: Option<Lang>, to: Lang, diff: usize) -> f64 {
        let mut effort = if diff < 3 { 0.6 } else { 1.0 };
        if a == b {
            effort *= 0.1;
        } else {
            let a: HashSet<char> = a.chars().collect();
            let b: HashSet<char> = b.chars().collect();
            let common = a.intersection(&b).count();
            if common as f64 / (a.len() + b.len() - common) as f64 > 0.8 {
                effort *= 0.7;
            }
        }
        if let Some(from) = from.filter(|l| *l != to) {
            let source = self.features.iter().find(|f| f.lang == from);
            let target = self.features.iter().find(|f| f.lang == to);
            if source.is_some_and(|f| f.matches(b)) || target.is_some_and(|f| !f.main.is_match(b)) {
                effort *= 0.5;
            }
        }
        let punctuation = |s: &str| s.chars().filter(|c| ".,!?;:\"()[]{}".contains(*c)).count();
        if diff > 10 && punctuation(a).abs_diff(punctuation(b)) < 2 {
            effort *= 0.8;
        }
        effort
    }
    fn repetition(&self, text: &str, lang: Lang) -> bool {
        let q = &self.quality;
        let len = text.chars().count();
        if len < q.word_repetition_min_words {
            return false;
        }
        let normalized = normalize_runs(text);
        let char_tokens = self
            .groups
            .iter()
            .find(|(_, g)| g.languages.iter().any(|c| language(c) == Some(lang)))
            .is_some_and(|(_, g)| g.tokenization_strategy == "char");
        let tokens: Vec<&str> = if char_tokens {
            normalized
                .char_indices()
                .map(|(i, c)| &normalized[i..i + c.len_utf8()])
                .collect()
        } else {
            normalized.split_whitespace().collect()
        };
        let mut counts: HashMap<&[&str], usize> = HashMap::new();
        for &n in &q.repetition_ngram_sizes {
            if tokens.len().saturating_sub(n) + 1 < q.word_repetition_min_count {
                continue;
            }
            counts.clear();
            for gram in tokens.windows(n) {
                *counts.entry(gram).or_default() += 1;
            }
            for (&gram, &count) in &counts {
                if count < q.word_repetition_min_count {
                    continue;
                }
                let mut size = 0;
                let mut letters = false;
                for c in gram
                    .iter()
                    .flat_map(|s| s.chars())
                    .filter(|c| !c.is_whitespace())
                {
                    size += 1;
                    letters |= c.is_alphabetic();
                }
                if size >= 3
                    && letters
                    && (size * count) as f64 / len as f64 >= q.word_repetition_ratio_threshold
                {
                    return true;
                }
            }
        }
        false
    }
}

// Upstream collapses runs of at least three characters to a single space-delimited token.
fn normalize_runs(text: &str) -> std::borrow::Cow<'_, str> {
    let mut chars = text.char_indices().peekable();
    let mut start = 0;
    let mut normalized = String::new();
    while let Some((index, ch)) = chars.next() {
        if chars.next_if(|&(_, next)| next == ch).is_none()
            || chars.next_if(|&(_, next)| next == ch).is_none()
        {
            continue;
        }
        while chars.next_if(|&(_, next)| next == ch).is_some() {}
        normalized.push_str(&text[start..index]);
        normalized.extend([' ', ch, ' ']);
        start = chars.peek().map_or(text.len(), |&(i, _)| i);
    }
    if start == 0 {
        return text.into();
    }
    normalized.push_str(&text[start..]);
    normalized.into()
}

fn invalid_tags() -> &'static Regex {
    static TAGS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"</?\s*[^>]+>").expect("static pattern"));
    &TAGS
}
fn invariant_identifier(text: &str) -> bool {
    text.len() <= 64
        && text.is_ascii()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-/@\\.:+#%?=&".contains(c))
        && (text.chars().all(|c| !c.is_alphabetic())
            || text
                .chars()
                .any(|c| c.is_ascii_digit() || "_/@\\".contains(c))
            || text.chars().all(|c| !c.is_ascii_lowercase())
            || text.chars().skip(1).any(|c| c.is_ascii_uppercase()))
}
// Trailing laughter and tears aren't Korean words. Keep syllables and standalone chat.
fn without_chat_suffix(text: &str) -> &str {
    let tone = |c| matches!(c, 'ㅋ' | 'ㅎ' | 'ㅠ' | 'ㅜ' | 'ㄷ' | 'ㄱ' | 'ᄏ' | 'ᄒ');
    let body = text.trim_end_matches(|c: char| !c.is_alphabetic() || tone(c));
    if !body.is_empty() && text[body.len()..].contains(tone) {
        body
    } else {
        text
    }
}

fn language_evidence(output: &str, to: Lang) -> std::borrow::Cow<'_, str> {
    let text = without_chat_suffix(output);
    // A single name or acronym can be longer than an entire CJK chat reply.
    if matches!(to, Lang::Cmn | Lang::Kor | Lang::Jpn)
        && text.chars().any(|c| !c.is_ascii() && c.is_alphabetic())
        && text.bytes().any(|b| b.is_ascii_uppercase())
    {
        static NAME: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?-u:\b[A-Z][a-zA-Z0-9]*\b)").expect("static pattern"));
        // Never erase a whole foreign sentence in title case or all caps.
        if NAME.find_iter(text).nth(2).is_none() {
            return NAME.replace_all(text, " ");
        }
    }
    text.into()
}

fn short_language(text: &str) -> Option<Lang> {
    let word = text
        .trim_matches(|c: char| !c.is_alphabetic())
        .to_lowercase();
    match word.as_str() {
        "hi" | "hello" | "hey" | "thanks" | "thank you" | "good morning" | "goodbye" => {
            Some(Lang::Eng)
        }
        "bonjour" | "merci" | "bonsoir" | "au revoir" => Some(Lang::Fra),
        "hallo" | "danke" | "guten morgen" => Some(Lang::Deu),
        "hola" | "gracias" | "buenos días" => Some(Lang::Spa),
        "obrigado" | "obrigada" => Some(Lang::Por),
        "ciao" | "grazie" => Some(Lang::Ita),
        _ if word.is_ascii()
            && word
                .split(|c: char| !c.is_ascii_alphabetic())
                .filter(|w| {
                    matches!(
                        *w,
                        "i" | "you" | "we" | "they" | "the" | "this" | "that" | "what" | "how"
                            | "are" | "is" | "can" | "do" | "will" | "your" | "my" | "please"
                    )
                })
                .nth(1)
                .is_some() =>
        {
            Some(Lang::Eng)
        }
        _ => None,
    }
}
const LANG_CODES: &[(&str, Lang)] = &[
    ("eo", Lang::Epo),
    ("en", Lang::Eng),
    ("ru", Lang::Rus),
    ("zh", Lang::Cmn),
    ("es", Lang::Spa),
    ("pt", Lang::Por),
    ("it", Lang::Ita),
    ("bn", Lang::Ben),
    ("fr", Lang::Fra),
    ("de", Lang::Deu),
    ("uk", Lang::Ukr),
    ("ka", Lang::Kat),
    ("ar", Lang::Ara),
    ("hi", Lang::Hin),
    ("ja", Lang::Jpn),
    ("he", Lang::Heb),
    ("yi", Lang::Yid),
    ("pl", Lang::Pol),
    ("am", Lang::Amh),
    ("jv", Lang::Jav),
    ("ko", Lang::Kor),
    ("no", Lang::Nob),
    ("da", Lang::Dan),
    ("sv", Lang::Swe),
    ("fi", Lang::Fin),
    ("tr", Lang::Tur),
    ("nl", Lang::Nld),
    ("hu", Lang::Hun),
    ("cs", Lang::Ces),
    ("el", Lang::Ell),
    ("bg", Lang::Bul),
    ("be", Lang::Bel),
    ("mr", Lang::Mar),
    ("kn", Lang::Kan),
    ("ro", Lang::Ron),
    ("sl", Lang::Slv),
    ("hr", Lang::Hrv),
    ("sr", Lang::Srp),
    ("mk", Lang::Mkd),
    ("lt", Lang::Lit),
    ("lv", Lang::Lav),
    ("et", Lang::Est),
    ("ta", Lang::Tam),
    ("vi", Lang::Vie),
    ("ur", Lang::Urd),
    ("th", Lang::Tha),
    ("gu", Lang::Guj),
    ("uz", Lang::Uzb),
    ("pa", Lang::Pan),
    ("az", Lang::Aze),
    ("id", Lang::Ind),
    ("te", Lang::Tel),
    ("fa", Lang::Pes),
    ("ml", Lang::Mal),
    ("or", Lang::Ori),
    ("my", Lang::Mya),
    ("ne", Lang::Nep),
    ("si", Lang::Sin),
    ("km", Lang::Khm),
    ("tk", Lang::Tuk),
    ("ak", Lang::Aka),
    ("zu", Lang::Zul),
    ("sn", Lang::Sna),
    ("af", Lang::Afr),
    ("la", Lang::Lat),
    ("sk", Lang::Slk),
    ("ca", Lang::Cat),
    ("tl", Lang::Tgl),
    ("hy", Lang::Hye),
    ("cy", Lang::Cym),
];
fn language(code: &str) -> Option<Lang> {
    match code {
        "zh-CN" | "zh-TW" => Some(Lang::Cmn),
        "nb" => Some(Lang::Nob),
        _ => LANG_CODES
            .iter()
            .find(|(key, _)| *key == code)
            .map(|(_, lang)| *lang)
            .or_else(|| Lang::from_code(code)),
    }
}
fn code(lang: Lang) -> &'static str {
    LANG_CODES
        .iter()
        .find(|(_, value)| *value == lang)
        .map_or_else(|| lang.code(), |(code, _)| *code)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settings(main: &str, modes: &str) -> Settings {
        Settings::from_yaml(
            &serde_yaml::from_str(main).unwrap(),
            &serde_yaml::from_str(modes).unwrap(),
        )
        .unwrap()
    }
    #[test]
    fn repeated_unicode_runs_keep_short_pairs_and_adjacent_token_boundaries() {
        assert_eq!(normalize_runs("zoo!!好好"), "zoo!!好好");
        assert_eq!(normalize_runs("好好好好哈哈哈test!!!"), " 好  哈 test ! ");
        assert_eq!(normalize_runs("A𠀀𠀀𠀀bbEND"), "A 𠀀 bbEND");
    }

    #[test]
    fn short_and_third_language_detection() {
        let s = Settings::default();
        for text in ["你好", "希望"] {
            assert_eq!(s.detect(text, Lang::Cmn), Some(Lang::Cmn));
        }
        assert_eq!(s.detect("Hi!", Lang::Cmn), Some(Lang::Eng));
        assert_eq!(s.detect("こんにちは", Lang::Cmn), Some(Lang::Jpn));
        assert_eq!(s.detect("안녕하세요", Lang::Cmn), Some(Lang::Kor));
        assert_eq!(s.detect("bonjour", Lang::Cmn), Some(Lang::Fra));
        assert_eq!(s.detect("123!?", Lang::Cmn), None);
    }

    #[test]
    fn chat_detection_uses_words_not_tone_or_mode() {
        let s = Settings::default();
        for (text, expected) in [
            ("今天开心吗ㅋㅋㅋ", Lang::Cmn),
            ("Hello，你今天有空吗？", Lang::Cmn),
            ("오늘 뭐해요ㅎㅎ", Lang::Kor),
            ("你好 오늘 뭐해요", Lang::Kor),
            ("I love you ❤️", Lang::Eng),
            ("Are you free tonight?", Lang::Eng),
            ("今日は元気ですか？", Lang::Jpn),
        ] {
            assert_eq!(s.detect_without_hint(text), Some(expected), "{text}");
            assert_eq!(s.detect(text, Lang::Kor), Some(expected), "{text}");
        }
        for text in ["สวัสดี", "Привет!"] {
            assert_ne!(s.detect(text, Lang::Cmn), Some(Lang::Cmn));
        }
    }

    #[test]
    fn mixed_replies_need_real_target_words() {
        let s = Settings::default();
        for output in ["你好ㅋㅋㅋㅋ！", "John，晚上好", "用API吧", "这个app挺好用"] {
            s.assess("오늘 뭐해요", output, Some(Lang::Kor), Lang::Cmn, false)
                .unwrap();
        }
        for output in ["오늘 뭐해요ㅎㅎ", "I am fine 你", "YES I AM FINE 好", "Привет"] {
            assert!(
                s.assess("오늘 뭐해요", output, Some(Lang::Kor), Lang::Cmn, false)
                    .is_err(),
                "{output}"
            );
        }
    }
    #[test]
    fn mixed_cjk_does_not_promote_a_single_non_han_character() {
        let s = Settings::default();
        assert_eq!(s.detect("中文あ", Lang::Jpn), Some(Lang::Cmn));
        assert_eq!(s.detect("中文한", Lang::Kor), Some(Lang::Cmn));
        assert_eq!(s.detect("あ", Lang::Cmn), Some(Lang::Jpn));
        assert_eq!(s.detect("한", Lang::Cmn), Some(Lang::Kor));
    }
    #[test]
    fn short_confidence_and_exclusive_features() {
        let high = settings(
            "language_detection: {short_text_confidence_threshold: 1.0, hint_bias: 0}",
            "language_features: {ru: {pattern: '[А-Яа-я]', exclusive: ['x']}}",
        );
        assert_eq!(high.detect("абx", Lang::Cmn), None);
        assert_eq!(high.detect("аб", Lang::Cmn), None);
        let low = settings(
            "language_detection: {short_text_confidence_threshold: 0.1, hint_bias: 0}",
            "language_features: {ru: {pattern: '[А-Яа-я]', exclusive: ['x']}}",
        );
        assert_eq!(low.detect("аб", Lang::Cmn), Some(Lang::Rus));
    }
    #[test]
    fn protocol_and_invariant_identifiers() {
        let s = Settings::default();
        for output in [
            "",
            "...",
            "您好",
            "\0",
            "<translation>Hello</translation>",
            "Language detection error, please specify input language explicitly.",
        ] {
            assert!(
                s.assess("您好", output, Some(Lang::Cmn), Lang::Eng, false)
                    .is_err()
            );
        }
        for text in ["OpenAI", "HTTP", "error_code", "v1.2.3", "123"] {
            assert!(
                s.assess(text, text, Some(Lang::Eng), Lang::Cmn, false)
                    .is_ok()
            );
        }
        assert!(
            s.assess("您好", "Hello!", Some(Lang::Cmn), Lang::Eng, false)
                .is_ok()
        );
        assert!(
            s.assess("<X>", "<X>", Some(Lang::Eng), Lang::Cmn, false)
                .is_err()
        );
        assert!(
            s.assess("Hello", "你好！", Some(Lang::Eng), Lang::Cmn, false)
                .is_ok()
        );
    }
    #[test]
    fn pair_precedence_and_partial_overlay() {
        let s = settings(
            "{}",
            "special_language_pairs:\n  '*-*': {min_char_ratio: 0.1, max_char_ratio: 9}\n  en-fr: {max_char_ratio: 2}\n  latin-latin: {max_char_ratio: 3}\n  'en-*': {max_char_ratio: 4}\n",
        );
        let p = s.policy();
        let rule = p.rule(Some(Lang::Fra), Lang::Eng);
        assert_eq!(rule.max_char_ratio, Some(2.0));
        assert_eq!(rule.min_char_ratio, Some(0.1));
        assert_eq!(p.rule(Some(Lang::Deu), Lang::Fra).max_char_ratio, Some(3.0));
        assert_eq!(p.rule(None, Lang::Eng).max_char_ratio, Some(9.0));
    }
    #[test]
    fn named_quality_rules_and_thresholds() {
        let s = settings(
            "translation_quality:\n  quality_issue_count_thresholds: {poor: 1, average: 1}\n",
            "special_language_pairs: {en-fr: {min_char_ratio: 0.8, max_char_ratio: 1.2}} ",
        );
        let err = s
            .assess(
                "Please send the document tomorrow morning.",
                "Oui.",
                Some(Lang::Eng),
                Lang::Fra,
                false,
            )
            .unwrap_err();
        assert!(err.to_string().contains("长度比例"));
        let err = s
            .assess(
                "你好，请明天给我回复。",
                "Hello 你好",
                Some(Lang::Cmn),
                Lang::Eng,
                false,
            )
            .unwrap_err();
        assert!(err.to_string().contains("源语言残留"));
        assert!(s.policy().repetition(
            "hello world friend hello world friend hello world friend",
            Lang::Eng
        ));
        assert!(
            !s.policy()
                .repetition("123 456 789 123 456 789 123 456 789", Lang::Eng)
        );
        assert!(
            s.policy()
                .repetition("明天去学校明天去学校明天去学校明天去学校", Lang::Cmn)
        );
        let p = s.policy();
        assert!(p.similarity_exceeds("Please send this message", "Please send this messages", 0.9));
        assert!(
            p.effort(
                "Please send this message",
                "Please send this messages",
                Some(Lang::Eng),
                Lang::Fra,
                1
            ) < 0.5
        );
    }
    #[test]
    fn ngrams_context_and_residue_exemptions() {
        let s = settings(
            "translation_quality: {similarity_short_text_threshold: 2}",
            "{}",
        );
        assert!(
            s.policy()
                .similarity_exceeds("abcdefghijk", "abcdefghijl", 0.7)
        );
        let s = settings(
            "translation_quality: {quality_issue_count_thresholds: {poor: 1, average: 1}}",
            "special_language_pairs: {zh-en: {allow_source_residue: true}}",
        );
        assert!(
            s.assess(
                "你好，请明天给我回复。",
                "Hello 你好",
                Some(Lang::Cmn),
                Lang::Eng,
                false
            )
            .is_ok()
        );
        let s = settings(
            "translation_quality: {quality_issue_count_thresholds: {poor: 1, average: 1}}",
            "{}",
        );
        // Similarity 0.75 triggers the cross-language rule, but not the context threshold.
        assert!(
            s.assess("abcd", "abce", Some(Lang::Eng), Lang::Fra, false)
                .is_err()
        );
        assert!(
            s.assess("abcd", "abce", Some(Lang::Eng), Lang::Fra, true)
                .is_ok()
        );
        let permissive = settings(
            "translation_quality: {non_target_char_ratio_threshold: 1.0}",
            "special_language_pairs: {zh-en: {allow_source_residue: true}}",
        );
        assert!(
            permissive
                .assess("你好", "Hello 你好", None, Lang::Eng, false)
                .is_ok()
        );
        let strict = settings(
            "translation_quality: {non_target_char_ratio_threshold: 0.0}",
            "special_language_pairs: {zh-en: {allow_source_residue: true}}",
        );
        assert!(
            strict
                .assess("你好", "Hello 你好", None, Lang::Eng, false)
                .is_err()
        );
    }

    #[test]
    fn special_pair_direction_detection_is_opt_in() {
        let settings = settings(
            "{}",
            "special_language_pairs: {zh-ja: {skip_source_detection: true}}",
        );
        assert!(settings.skip_source_detection(Lang::Cmn, Lang::Jpn));
        assert!(!settings.skip_source_detection(Lang::Cmn, Lang::Eng));
    }
    #[test]
    fn similarity_bounds_preserve_strict_thresholds_and_unicode() {
        fn reference(p: &Policy, a: &str, b: &str) -> f64 {
            let a = p.clean(a);
            let b = p.clean(b);
            if a.is_empty() || b.is_empty() {
                return 0.0;
            }
            if a == b {
                return 1.0;
            }
            if a.len() < p.quality.similarity_short_text_threshold
                && b.len() < p.quality.similarity_short_text_threshold
            {
                let mut table = vec![vec![0; b.len() + 1]; a.len() + 1];
                for (i, x) in a.iter().enumerate() {
                    for (j, y) in b.iter().enumerate() {
                        table[i + 1][j + 1] = if x == y {
                            table[i][j] + 1
                        } else {
                            table[i][j + 1].max(table[i + 1][j])
                        };
                    }
                }
                return 2.0 * table[a.len()][b.len()] as f64 / (a.len() + b.len()) as f64;
            }
            let mut n = p.quality.similarity_ngram_size;
            if a.len() < n || b.len() < n {
                n = p.quality.similarity_fallback_ngram_size;
            }
            if a.len() < n || b.len() < n {
                return 0.0;
            }
            let a: HashSet<_> = a.windows(n).collect();
            let b: HashSet<_> = b.windows(n).collect();
            let common = a.intersection(&b).count();
            common as f64 / (a.len() + b.len() - common) as f64
        }

        let mut p = Policy::default();
        assert_eq!(p.clean(" \tA\u{2003}B\n"), vec!['a', ' ', 'b']);
        assert_eq!(p.clean("ΟΣ"), vec!['ο', 'ς']);
        assert_eq!(p.clean("İ"), vec!['i', '\u{307}']);
        for cutoff in [0, 2, 100] {
            p.quality.similarity_short_text_threshold = cutoff;
            for (a, b) in [
                ("", "x"),
                ("!!!", "???"),
                ("A", "a"),
                ("a", "ab"),
                ("ab", "abc"),
                ("ab", "abcdefghijkl"),
                ("abcd", "abce"),
                ("abcd", "dcba"),
                ("abcdefgh", "ijklmnop"),
                ("abababab", "abababac"),
                ("abcabc", "abcabcabcabc"),
                ("ΟΣ", "ος"),
                ("İ", "i\u{307}"),
                ("你好，世界", "你好，朋友"),
                (" \tA\u{2003}B\n", "a b"),
            ] {
                let score = reference(&p, a, b);
                for threshold in [
                    0.0,
                    0.5,
                    0.7,
                    0.8,
                    1.0,
                    score,
                    (score - f64::EPSILON).max(0.0),
                    (score + f64::EPSILON).min(1.0),
                ] {
                    assert_eq!(
                        p.similarity_exceeds(a, b, threshold),
                        score > threshold,
                        "{a:?} / {b:?}, cutoff {cutoff}, threshold {threshold}"
                    );
                }
            }
        }
    }

    #[test]
    fn legacy_quality_bounds_are_optional_and_checked_without_echoing_input() {
        let modes = serde_yaml::from_str("{}").unwrap();
        let load = |thresholds: &str| {
            let main = format!("translation_quality: {{{thresholds}}}");
            Settings::from_yaml(&serde_yaml::from_str(&main).unwrap(), &modes)
        };
        for thresholds in [
            "quality_score_thresholds: {average: 0.4}, quality_issue_count_thresholds: {average: 3}",
            "quality_score_thresholds: {poor: 0.4, average: 0.4}",
            "quality_issue_count_thresholds: {poor: 3, average: 2}",
        ] {
            load(thresholds).unwrap();
        }
        for (key, bounds) in [
            ("quality_score_thresholds", "poor: -0.1"),
            ("quality_score_thresholds", "poor: .nan"),
            ("quality_score_thresholds", "poor: null"),
            ("quality_score_thresholds", "typo: private_value"),
            ("quality_issue_count_thresholds", "poor: 1, average: 2"),
            ("quality_issue_count_thresholds", "poor: private_value"),
            ("quality_issue_count_thresholds", "typo: private_value"),
        ] {
            let error = load(&format!("{key}: {{{bounds}}}")).unwrap_err().to_string();
            assert!(error.contains(key));
            assert!(!error.contains("private_value"));
        }
    }

    #[test]
    fn invalid_yaml_rules_fail_without_echoing_patterns() {
        for main in [
            "translation_quality: {similarity_ngram_size: 0}",
            "translation_quality: {quality_issue_count_thresholds: {poor: 0}}",
            "translation_quality: {quality_score_thresholds: {poor: 0.99, average: 0.5}}",
            "language_detection: {prob_weight: -1}",
        ] {
            assert!(
                Settings::from_yaml(
                    &serde_yaml::from_str(main).unwrap(),
                    &serde_yaml::from_str("{}").unwrap()
                )
                .is_err()
            );
        }
        for modes in [
            "language_features: []",
            "language_features: {en: {pattern: '['}}",
            "special_language_pairs: {en-fr: {min_char_ratio: 10, max_char_ratio: 1}}",
        ] {
            assert!(
                Settings::from_yaml(
                    &serde_yaml::from_str("{}").unwrap(),
                    &serde_yaml::from_str(modes).unwrap()
                )
                .is_err()
            );
        }
    }
}
