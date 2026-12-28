mod assessment;
mod detection;
mod policy;
mod similarity;

use policy::Policy;
use std::sync::{Arc, LazyLock};

#[derive(Clone, Debug, Default)]
pub(crate) struct Settings {
    policy: Option<Arc<Policy>>,
}

impl Settings {
    fn policy(&self) -> &Policy {
        static DEFAULT: LazyLock<Policy> = LazyLock::new(Policy::default);
        self.policy.as_deref().unwrap_or_else(|| &DEFAULT)
    }
}

fn is_han(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{20000}'..='\u{323af}'
    )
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

#[cfg(test)]
mod tests {
    use super::{assessment::normalize_runs, *};
    use std::collections::HashSet;
    use whatlang::Lang;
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
        let p = s.policy();
        let repeated = |text: &str, lang| p.repetition(text, text.chars().count(), p.group(lang));
        assert!(repeated(
            "hello world friend hello world friend hello world friend",
            Lang::Eng
        ));
        assert!(!repeated("123 456 789 123 456 789 123 456 789", Lang::Eng));
        assert!(repeated("明天去学校明天去学校明天去学校明天去学校", Lang::Cmn));
        assert!(p.similarity_exceeds("Please send this message", "Please send this messages", 0.9));
        assert!(
            similarity::effort(
                "Please send this message",
                "Please send this messages",
                1,
                p.feature(Lang::Eng),
                p.feature(Lang::Fra),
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
    fn toml_rules_accept_numeric_overrides_and_redact_invalid_patterns() {
        let rules = toml::from_str(
            r#"
            lang_detection_threshold = 1
            [special_language_pairs.en-fr]
            max_char_ratio = 2
            [translation_quality.quality_score_thresholds]
            average = 0.75
            poor = 0
            "#,
        )
        .unwrap();
        let s = Settings::from_toml(&rules).unwrap();
        let p = s.policy();
        assert_eq!(p.confidence, 1.0);
        assert_eq!(p.quality.quality_score_thresholds.average, 0.75);
        assert_eq!(p.rule(Some(Lang::Fra), Lang::Eng).max_char_ratio, Some(2.0));
        let rules = toml::from_str("language_features.en.pattern = 'private_value['").unwrap();
        let error = Settings::from_toml(&rules).unwrap_err();
        assert!(!format!("{error:#}").contains("private_value"));
    }

    #[test]
    fn invalid_yaml_rules_fail_without_echoing_patterns() {
        for main in [
            "translation_quality: {similarity_ngram_size: 0}",
            "translation_quality: {quality_score_thresholds: []}",
            "short_text_threshold: null",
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
            "language_features: {en: []}",
            "language_features: {en: {pattern: null}}",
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
