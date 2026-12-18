//! 拼音搜索关键词索引构建（对应 `shared/pinyin-keywords.ts`，基于 `pinyin 0.10`）。

use std::collections::HashSet;

use pinyin::ToPinyin;

/// 为单段文本生成全拼、首字母缩写及单字拼音去重关键词列表。
pub fn build_pinyin_keywords(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }

    let tokens: Vec<String> = text
        .chars()
        .map(|ch| {
            ch.to_pinyin()
                .map(|p| p.plain().to_string())
                .unwrap_or_else(|| ch.to_string())
        })
        .collect();

    let full: String = tokens.concat();
    let initials: String = tokens.iter().filter_map(|t| t.chars().next()).collect();

    let mut seen = HashSet::new();
    let mut result = Vec::new();

    for item in std::iter::once(full)
        .chain(std::iter::once(initials))
        .chain(tokens)
    {
        if seen.insert(item.clone()) {
            result.push(item);
        }
    }

    result
}

/// 为条目的中文名与原名组合生成搜索关键词列表。
pub fn build_subject_keywords(name_cn: Option<&str>, name: Option<&str>) -> Vec<String> {
    let mut keywords = Vec::new();
    if let Some(cn) = name_cn.filter(|s| !s.is_empty()) {
        keywords.extend(build_pinyin_keywords(cn));
    }
    if let Some(orig) = name.filter(|s| !s.is_empty()) {
        keywords.extend(build_pinyin_keywords(orig));
    }
    keywords
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_pinyin_full_initials_and_syllables() {
        assert!(build_pinyin_keywords("").is_empty());

        let frieren = build_pinyin_keywords("葬送的芙莉莲");
        assert_eq!(frieren[0], "zangsongdefulilian");
        assert_eq!(frieren[1], "zsdfll");
        assert!(frieren.contains(&"zang".to_string()));
        assert!(frieren.contains(&"lian".to_string()));

        let mixed = build_pinyin_keywords("Re:从零开始");
        assert_eq!(mixed[0], "Re:conglingkaishi");
        assert_eq!(mixed[1], "Re:clks");

        let subject_kw = build_subject_keywords(Some("魔法少女"), Some("Mahou"));
        assert!(subject_kw.contains(&"mfsn".to_string()));
        assert!(subject_kw.contains(&"Mahou".to_string()));
    }
}
