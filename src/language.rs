use anyhow::{Result, anyhow};
use whatlang::Lang;

#[cfg(any(windows, test))]
pub(crate) const PRIMARY_LANGUAGES: &[Lang] = &[
    Lang::Cmn, Lang::Eng, Lang::Jpn, Lang::Kor, Lang::Deu, Lang::Fra, Lang::Ita, Lang::Spa,
    Lang::Rus, Lang::Por, Lang::Ara, Lang::Vie, Lang::Tha, Lang::Khm,
];

const BUILT_INS: &[(Lang, &str, &str, &[&str])] = &[
    (Lang::Cmn, "zh", "中文", &["zh-cn", "zh-tw", "汉语", "chinese"]),
    (Lang::Eng, "en", "英语", &["英文", "english"]),
    (Lang::Jpn, "ja", "日语", &["日文", "japanese"]),
    (Lang::Kor, "ko", "韩语", &["韩文", "korean"]),
    (Lang::Deu, "de", "德语", &["德文", "german"]),
    (Lang::Fra, "fr", "法语", &["法文", "french"]),
    (Lang::Ita, "it", "意大利语", &["意大利文", "italian"]),
    (Lang::Spa, "es", "西班牙语", &["西班牙文", "spanish"]),
    (Lang::Rus, "ru", "俄语", &["俄文", "russian"]),
    (Lang::Por, "pt", "葡萄牙语", &["葡萄牙文", "portuguese"]),
    (Lang::Ara, "ar", "阿拉伯语", &["阿拉伯文", "arabic"]),
    (Lang::Vie, "vi", "越南语", &["越南文", "vietnamese"]),
    (Lang::Tha, "th", "泰语", &["泰文", "thai"]),
    (Lang::Khm, "km", "高棉语", &["高棉文", "柬埔寨语", "cambodian", "khmer"]),
];

pub(crate) fn parse(name: &str) -> Result<Lang> {
    let name = name.to_ascii_lowercase();
    BUILT_INS
        .iter()
        .find(|(_, code, label, aliases)| {
            name == *code || name == *label || aliases.contains(&name.as_str())
        })
        .map(|entry| entry.0)
        .or_else(|| Lang::from_code(&name))
        .ok_or_else(|| anyhow!("翻译模式语言不受支持"))
}

pub(crate) fn primary(name: &str) -> Result<Lang> {
    parse(name.trim()).map_err(|_| anyhow!("不支持的主语言"))
}

pub(crate) fn label(lang: Lang) -> &'static str {
    BUILT_INS
        .iter()
        .find(|entry| entry.0 == lang)
        .map_or_else(|| lang.eng_name(), |entry| entry.2)
}

pub(crate) fn code(lang: Lang) -> &'static str {
    BUILT_INS
        .iter()
        .find(|entry| entry.0 == lang)
        .map_or_else(|| lang.code(), |entry| entry.1)
}

// Quality YAML accepts additional short codes, not display names or mode aliases.
const QUALITY_CODES: &[(&str, Lang)] = &[
    ("eo", Lang::Epo),
    ("bn", Lang::Ben),
    ("uk", Lang::Ukr),
    ("ka", Lang::Kat),
    ("hi", Lang::Hin),
    ("he", Lang::Heb),
    ("yi", Lang::Yid),
    ("pl", Lang::Pol),
    ("am", Lang::Amh),
    ("jv", Lang::Jav),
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
    ("ur", Lang::Urd),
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

pub(crate) fn quality_language(code: &str) -> Option<Lang> {
    match code {
        "zh-CN" | "zh-TW" => Some(Lang::Cmn),
        "nb" => Some(Lang::Nob),
        _ => BUILT_INS
            .iter()
            .find(|entry| entry.1 == code)
            .map(|entry| entry.0)
            .or_else(|| {
                QUALITY_CODES
                    .iter()
                    .find(|(key, _)| *key == code)
                    .map(|(_, lang)| *lang)
            })
            .or_else(|| Lang::from_code(code)),
    }
}

pub(crate) fn quality_code(lang: Lang) -> &'static str {
    QUALITY_CODES
        .iter()
        .find(|(_, value)| *value == lang)
        .map_or_else(|| code(lang), |(code, _)| *code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_and_primary_aliases_do_not_expand_quality_yaml() -> Result<()> {
        assert_eq!(parse("Zh-TW")?, Lang::Cmn);
        assert_eq!(primary(" Khmer ")?, Lang::Khm);
        assert_eq!(parse("柬埔寨语")?, Lang::Khm);
        assert!(parse(" Khmer ").is_err());
        assert_eq!(quality_language("zh-TW"), Some(Lang::Cmn));
        for alias in ["zh-tw", "Khmer", "中文", "EN"] {
            assert_eq!(quality_language(alias), None);
        }
        Ok(())
    }

    #[test]
    fn quality_short_codes_do_not_change_persisted_primary_codes() -> Result<()> {
        for alias in ["nb", "no", "nob"] {
            assert_eq!(quality_language(alias), Some(Lang::Nob));
        }
        assert_eq!(quality_code(Lang::Nob), "no");
        assert_eq!(code(primary("NOB")?), "nob");
        assert!(primary("nb").is_err());
        for &lang in PRIMARY_LANGUAGES {
            assert_eq!(quality_language(code(lang)), Some(lang));
            assert_eq!(quality_code(lang), code(lang));
        }
        Ok(())
    }
}
