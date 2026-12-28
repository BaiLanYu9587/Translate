use super::{
    Settings,
    policy::{DEFAULT_NON_TARGET_RATIO, Policy},
    similarity, without_chat_suffix,
};
use anyhow::{Result, ensure};
use regex::Regex;
use std::{collections::HashMap, sync::LazyLock};
use whatlang::{Lang, Script};

impl Settings {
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
            !output
                .trim_end_matches('.')
                .eq_ignore_ascii_case(crate::prompt::LANGUAGE_ERROR.trim_end_matches('.')),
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
        let source_group = from.and_then(|l| p.group(l));
        let target_group = p.group(to);
        let same_group = source_group.is_some() && source_group == target_group;
        let rule = p.rule_for_groups(from, to, source_group, target_group);
        let target = p.feature(to);
        let source_feature = from.and_then(|lang| {
            if lang == to { target } else { p.feature(lang) }
        });
        let cross_language = from.is_some_and(|lang| lang != to);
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
        let alphabetic = evidence.chars().filter(|c| c.is_alphabetic()).count();
        ensure!(
            alphabetic > 0 || !source.chars().any(char::is_alphabetic),
            "译文缺少文字"
        );
        if let Some(script) = whatlang::detect_script(evidence) {
            ensure!(
                script.langs().contains(&to) || script == Script::Mandarin && to == Lang::Jpn,
                "译文不是目标文字"
            );
            if evidence.chars().nth(23).is_some()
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
        let diff = source_len.abs_diff(output_len);
        if p.similarity_exceeds(source, output, similarity_threshold)
            && (cross_language && diff < q.min_translation_length_diff
                || similarity::effort(
                    source,
                    output,
                    diff,
                    source_feature.filter(|_| cross_language),
                    target.filter(|_| cross_language),
                ) < q.effort_score_threshold)
        {
            issues.push("相似度过高或翻译工作量不足");
            score *= 0.7;
        }
        let mut source_chars = 0;
        let mut residue = 0;
        let check_residue = cross_language && !same_group && rule.allow_source_residue != Some(true);
        if let Some(feature) = source_feature {
            let count_residue = check_residue && !feature.excluded(evidence);
            let count_source = alphabetic > 0 && target.is_some();
            if count_source || count_residue {
                for m in feature.main.find_iter(evidence) {
                    if count_source {
                        source_chars += m.as_str().chars().filter(|c| c.is_alphabetic()).count();
                    }
                    // Shared alphabets cannot distinguish residue (e.g. English from French).
                    if count_residue && target.is_none_or(|t| !t.main.is_match(m.as_str())) {
                        residue += m.as_str().chars().count();
                    }
                }
            }
        }
        if alphabetic > 0 && let Some(feature) = target {
            let mut target_chars = if from == Some(to) {
                source_chars
            } else {
                feature
                    .main
                    .find_iter(evidence)
                    .map(|m| m.as_str().chars().filter(|c| c.is_alphabetic()).count())
                    .sum::<usize>()
            };
            if to == Lang::Jpn {
                target_chars += evidence.chars().filter(|&c| super::is_han(c)).count();
            }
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
        if p.repetition(output, output_len, target_group) {
            issues.push("内容重复");
            score *= q.penalties.repetition;
        }
        if residue > 0 && residue as f64 / output_len as f64 > q.source_char_ratio_threshold {
            issues.push("源语言残留");
            score *= q.penalties.residue;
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

impl Policy {
    pub(super) fn repetition(&self, text: &str, len: usize, group: Option<&str>) -> bool {
        let q = &self.quality;
        if len < q.word_repetition_min_words {
            return false;
        }
        let normalized = normalize_runs(text);
        let char_tokens = self.char_tokens(group);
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
pub(super) fn normalize_runs(text: &str) -> std::borrow::Cow<'_, str> {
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
