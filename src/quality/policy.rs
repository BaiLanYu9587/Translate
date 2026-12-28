use super::Settings;
use crate::language::{quality_code, quality_language};
use anyhow::{Result, ensure};
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};
use whatlang::Lang;

#[derive(Clone, Debug)]
pub(super) struct Policy {
    pub(super) detection: Detection,
    pub(super) quality: Quality,
    pub(super) short_text_threshold: usize,
    pub(super) confidence: f64,
    pub(super) features: Vec<Feature>,
    groups: Vec<(String, Group)>,
    pairs: BTreeMap<String, Pair>,
    pub(super) symbols: Regex,
    pub(super) illegal: Option<Regex>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub(super) struct Detection {
    pub(super) ambiguity_factor: f64,
    pub(super) hint_bias: f64,
    pub(super) prob_weight: f64,
    pub(super) feature_weight: f64,
    pub(super) short_text_prob_weight: f64,
    pub(super) short_text_feature_weight: f64,
    pub(super) min_char_threshold: usize,
    pub(super) short_text_confidence_threshold: f64,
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
pub(super) struct Quality {
    pub(super) similarity_short_text_threshold: usize,
    pub(super) similarity_ngram_size: usize,
    pub(super) similarity_fallback_ngram_size: usize,
    pub(super) cross_lang_high_similarity_threshold: f64,
    pub(super) context_aware_similarity_threshold: f64,
    pub(super) min_translation_length_diff: usize,
    pub(super) effort_score_threshold: f64,
    #[serde(deserialize_with = "mapping")]
    pub(super) quality_score_thresholds: ScoreThresholds,
    #[serde(deserialize_with = "mapping")]
    pub(super) quality_issue_count_thresholds: IssueThresholds,
    pub(super) word_repetition_min_words: usize,
    pub(super) word_repetition_ratio_threshold: f64,
    pub(super) word_repetition_min_count: usize,
    pub(super) repetition_ngram_sizes: Vec<usize>,
    pub(super) source_char_ratio_threshold: f64,
    pub(super) non_target_char_ratio_threshold: f64,
    pub(super) penalties: Penalties,
}

pub(super) const DEFAULT_NON_TARGET_RATIO: f64 = 0.2;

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
#[serde(default, deny_unknown_fields)]
pub(super) struct ScoreThresholds {
    pub(super) average: f64,
    #[serde(deserialize_with = "present")]
    poor: Option<f64>,
}
impl Default for ScoreThresholds {
    fn default() -> Self {
        Self {
            average: 0.85,
            poor: None,
        }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct IssueThresholds {
    pub(super) average: usize,
    #[serde(deserialize_with = "present")]
    poor: Option<usize>,
}
impl Default for IssueThresholds {
    fn default() -> Self {
        Self {
            average: 1,
            poor: None,
        }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub(super) struct Penalties {
    pub(super) invalid_tags: f64,
    pub(super) length_mismatch: f64,
    pub(super) repetition: f64,
    pub(super) residue: f64,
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
pub(super) struct Feature {
    pub(super) lang: Lang,
    pub(super) main: Regex,
    exclusive: Vec<Regex>,
}
impl Feature {
    pub(super) fn matches(&self, text: &str) -> bool {
        self.main.is_match(text) && !self.excluded(text)
    }
    pub(super) fn excluded(&self, text: &str) -> bool {
        self.exclusive.iter().any(|r| r.is_match(text))
    }
    pub(super) fn coverage(&self, text: &str, len: usize) -> f64 {
        let mut matches = self.main.find_iter(text).peekable();
        if len == 0 || matches.peek().is_none() || self.excluded(text) {
            return 0.0;
        }
        matches.map(|m| m.as_str().chars().count()).sum::<usize>() as f64 / len as f64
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
pub(super) struct Pair {
    pub(super) min_char_ratio: Option<f64>,
    pub(super) max_char_ratio: Option<f64>,
    pub(super) allow_source_residue: Option<bool>,
    pub(super) allow_short_text_mismatch: Option<bool>,
    pub(super) skip_source_detection: Option<bool>,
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

// Missing fields inherit defaults, but an explicit YAML null is not a valid override.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Rules {
    language_detection: Detection,
    translation_quality: Quality,
    #[serde(deserialize_with = "present")]
    short_text_threshold: Option<usize>,
    #[serde(deserialize_with = "present")]
    lang_detection_threshold: Option<f64>,
    #[serde(deserialize_with = "present")]
    common_symbols: Option<String>,
    illegal_chars: String,
}

// Derived structs also accept positional sequences. Named rule maps must not.
fn mapping<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Mapping<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Mapping<T> {
        type Value = T;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("配置映射")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
    }
    deserializer.deserialize_map(Mapping(std::marker::PhantomData))
}

#[derive(Deserialize)]
#[serde(transparent)]
struct Pattern(#[serde(deserialize_with = "mapping")] PatternFields);

#[derive(Default, Deserialize)]
#[serde(default)]
struct PatternFields {
    pattern: String,
    exclusive: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Languages {
    #[serde(deserialize_with = "entries")]
    language_features: Option<Vec<(String, Pattern)>>,
    #[serde(deserialize_with = "entries")]
    special_language_groups: Option<Vec<(String, Group)>>,
    #[serde(deserialize_with = "entries")]
    special_language_pairs: Option<Vec<(String, Pair)>>,
}

// Preserve mapping order: the first matching group wins, and aliases can override features.
fn entries<'de, D, T>(deserializer: D) -> Result<Option<Vec<(String, T)>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Entries<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Entries<T> {
        type Value = Vec<(String, T)>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("语言规则映射")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0));
            while let Some(entry) = map.next_entry()? {
                entries.push(entry);
            }
            Ok(entries)
        }
    }
    deserializer
        .deserialize_map(Entries(std::marker::PhantomData))
        .map(Some)
}

#[derive(Deserialize)]
struct Document {
    #[serde(flatten)]
    rules: Rules,
    #[serde(flatten)]
    languages: Languages,
}

fn invalid_rules<E>(_: E) -> anyhow::Error {
    anyhow::anyhow!(
        "语言或质量配置格式无效，请检查字段类型及 quality_score_thresholds、quality_issue_count_thresholds"
    )
}

impl Settings {
    pub(crate) fn from_toml(rules: &toml::Table) -> Result<Self> {
        let document: Document = toml::Value::Table(rules.clone())
            .try_into()
            .map_err(invalid_rules)?;
        Self::decode(document.rules, document.languages)
    }

    pub(crate) fn from_yaml(main: &serde_yaml::Value, modes: &serde_yaml::Value) -> Result<Self> {
        ensure!(
            main.is_mapping() && modes.is_mapping(),
            "语言和质量配置必须是映射"
        );
        let rules = Rules::deserialize(main).map_err(invalid_rules)?;
        let languages = Languages::deserialize(modes)
            .map_err(|_| anyhow::anyhow!("语言特征、语言组或语言对规则格式无效"))?;
        Self::decode(rules, languages)
    }

    fn decode(rules: Rules, languages: Languages) -> Result<Self> {
        let mut policy = Policy {
            detection: rules.language_detection,
            quality: rules.translation_quality,
            ..Policy::default()
        };
        if let Some(threshold) = rules.short_text_threshold {
            policy.short_text_threshold = threshold;
        }
        if let Some(confidence) = rules.lang_detection_threshold {
            policy.confidence = confidence;
        }
        if let Some(pattern) = rules.common_symbols {
            policy.symbols = compile(&pattern)?;
        }
        if !rules.illegal_chars.is_empty() {
            policy.illegal = Some(compile(&rules.illegal_chars)?);
        }
        for (code, Pattern(feature)) in languages.language_features.unwrap_or_default() {
            let pattern = feature.pattern.trim();
            let main = (!pattern.is_empty()).then(|| compile(pattern)).transpose()?;
            let exclusive = feature
                .exclusive
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(compile)
                .collect::<Result<Vec<_>>>()?;
            if let Some(lang) = quality_language(&code) {
                policy.features.retain(|f| f.lang != lang);
                if let Some(main) = main {
                    policy.features.push(Feature {
                        lang,
                        main,
                        exclusive,
                    });
                }
            }
        }
        if let Some(groups) = languages.special_language_groups {
            for (_, group) in &groups {
                ensure!(
                    matches!(group.tokenization_strategy.as_str(), "char" | "space"),
                    "分词策略必须是 char 或 space"
                );
            }
            policy.groups = groups;
        }
        for (name, pair) in languages.special_language_pairs.unwrap_or_default() {
            ensure!(name.contains('-'), "语言对必须包含分隔符");
            policy.pairs.entry(name).or_default().overlay(&pair);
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
        // Legacy poor bounds are checked at load time; only average controls acceptance.
        let scores = &q.quality_score_thresholds;
        let issues = &q.quality_issue_count_thresholds;
        ensure!(
            scores.poor.is_none_or(|v| unit(v) && v <= scores.average),
            "quality_score_thresholds.poor 必须在 0 到 1 之间且不大于 average"
        );
        ensure!(
            issues.poor.is_none_or(|v| v > 0 && v >= issues.average),
            "quality_issue_count_thresholds.poor 必须是正整数且不小于 average"
        );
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

    pub(super) fn feature(&self, lang: Lang) -> Option<&Feature> {
        self.features.iter().find(|f| f.lang == lang)
    }

    pub(super) fn group(&self, lang: Lang) -> Option<&str> {
        self.groups
            .iter()
            .find(|(_, group)| {
                group
                    .languages
                    .iter()
                    .any(|code| quality_language(code) == Some(lang))
            })
            .map(|(name, _)| name.as_str())
    }

    pub(super) fn char_tokens(&self, group: Option<&str>) -> bool {
        self.groups
            .iter()
            .find(|(name, _)| Some(name.as_str()) == group)
            .is_some_and(|(_, group)| group.tokenization_strategy == "char")
    }

    pub(super) fn rule(&self, source: Option<Lang>, target: Lang) -> Pair {
        self.rule_for_groups(
            source,
            target,
            source.and_then(|s| self.group(s)),
            self.group(target),
        )
    }

    pub(super) fn rule_for_groups(
        &self,
        source: Option<Lang>,
        target: Lang,
        sg: Option<&str>,
        tg: Option<&str>,
    ) -> Pair {
        let mut rule = self.pairs.get("*-*").cloned().unwrap_or_default();
        let Some(source) = source else {
            return rule;
        };
        let s = quality_code(source);
        let t = quality_code(target);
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
}
