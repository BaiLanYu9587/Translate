use super::policy::{Feature, Policy};
use std::collections::HashSet;

impl Policy {
    pub(super) fn clean(&self, text: &str) -> Vec<char> {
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
    pub(super) fn similarity_exceeds(&self, a: &str, b: &str, threshold: f64) -> bool {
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
}

pub(super) fn effort(
    a: &str,
    b: &str,
    diff: usize,
    source: Option<&Feature>,
    target: Option<&Feature>,
) -> f64 {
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
    if source.is_some_and(|f| f.matches(b)) || target.is_some_and(|f| !f.main.is_match(b)) {
        effort *= 0.5;
    }
    let punctuation = |s: &str| s.chars().filter(|c| ".,!?;:\"()[]{}".contains(*c)).count();
    if diff > 10 && punctuation(a).abs_diff(punctuation(b)) < 2 {
        effort *= 0.8;
    }
    effort
}
