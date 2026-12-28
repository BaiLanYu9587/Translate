use super::{Settings, without_chat_suffix};
use whatlang::Lang;

impl Settings {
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
                han + usize::from(super::is_han(c)),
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
        // A name in another script shouldn't outweigh a sentence. Count words, not
        // bytes or letters: a long brand or identifier is still only one word.
        let cjk = han + kana + hangul;
        if let Some(lang) = script
            && text
                .split_whitespace()
                .filter(|word| word.chars().any(|c| c.is_lowercase() || c.is_uppercase()))
                .nth(cjk.max(3))
                .is_none()
        {
            let feature = p.feature(lang);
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
            let conflict =
                !scores.is_empty() && p.feature(info.lang()).is_some_and(|f| !f.matches(text));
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
        _ if word.chars().all(|c| c.is_ascii() || super::is_han(c))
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
