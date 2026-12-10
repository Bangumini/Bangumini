//! 条目名称复制与季度后缀剥离（对应 `src/api/subject-title-copy.ts`）。

use std::sync::LazyLock;

use regex::Regex;

const SEASON_NUMBER_PATTERN: &str = "[0-9０-９一二两三四五六七八九十百]+";
const TITLE_PART_SEPARATOR_PATTERN: &str =
    r"(?:\s+|[\u3000:：\-—–~～·・,，、/!！?？|｜()\[\]（）【】「」『』《》]+)";

static SEASON_SEGMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    let marker = format!(
        r"(?:第\s*{num}\s*(?:季|期|部|クール)|{num}\s*期|[0-9０-９]+(?:st|nd|rd|th)?\s*(?:season|cour|part)|season\s*[0-9０-９]+|cour\s*[0-9０-９]+|part\s*[0-9０-９]+)",
        num = SEASON_NUMBER_PATTERN
    );
    // Rust regex 不支持前瞻 `(?=...)`，用命名捕获组 `seg` + 后继定界符，并在循环中从 `seg.end()` 继续扫描。
    let pattern = format!(
        r"(?i)(?P<seg>(?:^|{sep}){marker})(?:$|{sep})",
        sep = TITLE_PART_SEPARATOR_PATTERN,
        marker = marker
    );
    Regex::new(&pattern).expect("valid SEASON_SEGMENT_RE")
});

static SEASON_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    let marker = format!(
        r"(?:第\s*{num}\s*(?:季|期|部|クール)|{num}\s*期|[0-9０-９]+(?:st|nd|rd|th)?\s*(?:season|cour|part)|season\s*[0-9０-９]+|cour\s*[0-9０-９]+|part\s*[0-9０-９]+)",
        num = SEASON_NUMBER_PATTERN
    );
    let pattern = format!(r"(?i)\s*{marker}$");
    Regex::new(&pattern).expect("valid SEASON_SUFFIX_RE")
});

static ORPHAN_SEPARATOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s+[:：\-—–~～·・,，、/!！?？|｜]+\s+").expect("valid ORPHAN_SEPARATOR_RE")
});

static LEADING_SEPARATOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[\s\u3000:：\-—–~～·・,，、/!！?？|｜()\[\]（）【】「」『』《》]+")
        .expect("valid LEADING_SEPARATOR_RE")
});

static TRAILING_SEPARATOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\s\u3000:：\-—–~～·・,，、/!！?？|｜()\[\]（）【】「」『』《》]+$")
        .expect("valid TRAILING_SEPARATOR_RE")
});

static DUPLICATE_SPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s{2,}").expect("valid DUPLICATE_SPACE_RE"));

fn replace_season_segments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    while pos <= input.len() {
        let Some(caps) = SEASON_SEGMENT_RE.captures_at(input, pos) else {
            out.push_str(&input[pos..]);
            break;
        };
        let seg = caps.name("seg").expect("seg group present");
        out.push_str(&input[pos..seg.start()]);
        out.push(' ');
        if seg.end() == pos {
            // 防御性步进，避免零宽匹配死循环（实际上 marker 始终非空）。
            if let Some(ch) = input[pos..].chars().next() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        } else {
            pos = seg.end();
        }
    }
    out
}

/// 剥离标题中的中日英文季度标号，若剥离后为空则回退原标题。
pub fn strip_subject_title_season(title: &str) -> String {
    let step1 = replace_season_segments(title);
    let step2 = SEASON_SUFFIX_RE.replace(&step1, "");
    let step3 = ORPHAN_SEPARATOR_RE.replace_all(&step2, " ");
    let step4 = DUPLICATE_SPACE_RE.replace_all(&step3, " ");
    let step5 = LEADING_SEPARATOR_RE.replace(&step4, "");
    let step6 = TRAILING_SEPARATOR_RE.replace(&step5, "");
    let trimmed = step6.trim();

    if trimmed.is_empty() {
        title.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 根据用户设置返回待复制的条目标题。
pub fn get_subject_title_for_copy(title: &str, with_season: bool) -> String {
    if with_season {
        title.to_string()
    } else {
        strip_subject_title_season(title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_season_markers_matching_mjs_suite() {
        let cases = [
            ("葬送的芙莉莲 第2季", "葬送的芙莉莲"),
            ("碧蓝航线：微速前行！第二季", "碧蓝航线：微速前行"),
            ("咒术回战 第2期 怀玉・玉折", "咒术回战 怀玉・玉折"),
            ("第三季 反击篇", "反击篇"),
            ("第2期 某某动画", "某某动画"),
            (
                "無職転生 II ～異世界行ったら本気だす～ 第2クール",
                "無職転生 II ～異世界行ったら本気だす",
            ),
            (
                "Re:ゼロから始める異世界生活 3rd season 反撃編",
                "Re:ゼロから始める異世界生活 反撃編",
            ),
            ("Some Anime Season 2", "Some Anime"),
            ("Some Anime Season 2 Part 1", "Some Anime"),
            ("3rd Season Some Anime", "Some Anime"),
            ("夏目友人帐", "夏目友人帐"),
            ("22/7", "22/7"),
            ("Season of the Witch", "Season of the Witch"),
        ];

        for (input, expected) in cases {
            assert_eq!(strip_subject_title_season(input), expected, "input={input}");
        }
    }

    #[test]
    fn get_subject_title_for_copy_respects_toggle() {
        assert_eq!(
            get_subject_title_for_copy("葬送的芙莉莲 第2季", true),
            "葬送的芙莉莲 第2季"
        );
        assert_eq!(
            get_subject_title_for_copy("葬送的芙莉莲 第2季", false),
            "葬送的芙莉莲"
        );
    }
}
