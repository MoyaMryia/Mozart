//! 译文质检（SPEC-05）：共用空串、同源、长度比、整词复读、截断与上下文检查。
//! 英文沿用旧质检；中文按汉字、重复片段和源文数字判定。拒绝原因经字幕可查。

use crate::checks::{self, ContextItem};
use mozart_core::config::TargetLanguage;
use std::collections::HashMap;

/// 译文/原文字符数比超过上限视为异常（v1 补充规则；放行正常中译英短句与术语长句扩展，
/// 仍拦截上文泄漏与极端扩写）。
pub const MAX_LENGTH_RATIO: f64 = 6.5;
/// 英文译文与原文字符数比的下限；中文短答以汉字下限判定。
pub const MIN_LENGTH_RATIO: f64 = 0.1;
// 允许单字符原文译成短词组，不放行长句。
const MIN_SOURCE_CHARS_FOR_UPPER_RATIO: usize = 2;
/// 同一非虚词出现总次数超过该值视为过度重复（v1 补充规则）。
pub const MAX_WORD_REPEATS: usize = 5;
/// 任意词（含英文虚词）连续出现达到该次数视为退化复读（v1 补充规则）。
pub const MAX_CONSECUTIVE_WORD_REPEATS: usize = 3;
/// 原文自身存在连续叠词时，允许肯定/感叹短词最多连续 3 次（第 4 次拒）。
const MAX_CONSECUTIVE_AFFIRMATIVE_REPEATS: usize = 4;
const AFFIRMATIVE_REPEAT_TOKENS: &[&str] = &[
    "yeah", "yes", "no", "ok", "okay", "ha", "oh", "uh", "um",
];
const LEAKED_PROMPT_PHRASES: &[&str] = &[
    "based on the above information",
    "translate the following text",
    "参考上面的信息",
    "把下面的文本翻译为",
    "将以下文本翻译为",
    "注意只需要输出翻译后的结果",
    "不要额外解释",
    "注意不需要翻译上文",
];

fn has_leaked_prompt_instruction(source: &str, text: &str) -> bool {
    let source_lower = source.to_ascii_lowercase();
    let text_lower = text.to_ascii_lowercase();
    LEAKED_PROMPT_PHRASES
        .iter()
        .any(|phrase| text_lower.contains(phrase) && !source_lower.contains(phrase))
}

fn source_has_repetition(source: &str) -> bool {
    let mut prev_non_ascii: Option<char> = None;
    let mut prev_ascii_word: Option<&str> = None;
    let mut word_start: Option<usize> = None;

    for (idx, c) in source.char_indices() {
        if c.is_ascii_alphanumeric() {
            prev_non_ascii = None;
            if word_start.is_none() {
                word_start = Some(idx);
            }
            continue;
        }
        if let Some(start) = word_start.take() {
            let word = &source[start..idx];
            if prev_ascii_word.is_some_and(|prev| prev.eq_ignore_ascii_case(word)) {
                return true;
            }
            prev_ascii_word = Some(word);
        }
        if !c.is_alphanumeric() {
            continue;
        }
        prev_ascii_word = None;
        if prev_non_ascii == Some(c) {
            return true;
        }
        prev_non_ascii = Some(c);
    }

    if let Some(start) = word_start {
        let word = &source[start..];
        if prev_ascii_word.is_some_and(|prev| prev.eq_ignore_ascii_case(word)) {
            return true;
        }
    }
    false
}

/// 按 Unicode 字母与数字计数，包含汉字，排除标点和空白。
pub fn content_char_count(text: &str) -> usize {
    text.chars().filter(|c| c.is_alphanumeric()).count()
}

/// 英文高频虚词：正常长句中高频出现，不计入 `MAX_WORD_REPEATS`。
const REPEAT_STOPWORDS: &[&str] = &[
    "the", "a", "an", "to", "of", "and", "in", "on", "for", "is", "it", "that", "this", "with",
    "as", "at", "by", "from", "or", "be", "are", "was", "were", "i", "you", "we", "they", "he",
    "she", "not", "but", "so", "if", "have", "has", "had", "do", "does", "did", "will", "would",
    "can", "could",
];

fn normalize_repeat_word(word: &str) -> String {
    word.trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase()
}

/// 合格返回 Ok；拒绝返回原因（旧实现 "Translation rejected: ..." 格式）。
/// source 为纠错后原文；finish_reason 来自 HTTP 响应；context 为先前句对。
pub fn check(
    target: TargetLanguage,
    source: &str,
    translation: &str,
    finish_reason: Option<&str>,
    context: &[ContextItem],
) -> Result<(), String> {
    let trimmed = translation.trim();
    if trimmed.is_empty() {
        return Err("empty translation".to_string());
    }
    let source = source.trim();
    if trimmed == source {
        return Err("translation identical to source".to_string());
    }
    let source_chars = content_char_count(source);
    let translated_chars = content_char_count(trimmed);
    if translated_chars == 0 {
        return Err("translation has no alphanumeric content".to_string());
    }
    let upper_base = source_chars.max(MIN_SOURCE_CHARS_FOR_UPPER_RATIO) as f64;
    let ratio = translated_chars as f64 / source_chars.max(1) as f64;
    if translated_chars as f64 > MAX_LENGTH_RATIO * upper_base
        || (target == TargetLanguage::En && ratio < MIN_LENGTH_RATIO)
    {
        return Err(format!("length ratio {ratio:.2} out of range"));
    }
    let source_repeats = source_has_repetition(source);
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut prev_word: Option<String> = None;
    let mut consecutive = 0usize;
    for raw_word in trimmed.split_whitespace() {
        let word = normalize_repeat_word(raw_word);
        if word.is_empty() {
            continue;
        }
        if prev_word.as_deref() == Some(word.as_str()) {
            consecutive += 1;
            let limit = if source_repeats && AFFIRMATIVE_REPEAT_TOKENS.contains(&word.as_str()) {
                MAX_CONSECUTIVE_AFFIRMATIVE_REPEATS
            } else {
                MAX_CONSECUTIVE_WORD_REPEATS
            };
            if consecutive >= limit {
                return Err(format!(
                    "word repeated {consecutive} times consecutively: {word}"
                ));
            }
        } else {
            prev_word = Some(word.clone());
            consecutive = 1;
        }
        if REPEAT_STOPWORDS.contains(&word.as_str()) {
            continue;
        }
        let count = counts.entry(word.clone()).or_insert(0);
        *count += 1;
        if *count > MAX_WORD_REPEATS {
            return Err(format!(
                "word repeated more than {MAX_WORD_REPEATS} times: {word}"
            ));
        }
    }

    let mut reasons = Vec::new();
    let missing = match target {
        TargetLanguage::En => checks::missing_numbers(source, trimmed),
        TargetLanguage::Zh => checks::missing_numbers_in_chinese(source, trimmed),
    };
    if !missing.is_empty() {
        reasons.push(format!("required numerals missing: {}", missing.join(", ")));
    }
    match target {
        TargetLanguage::En => english_fidelity_checks(source, trimmed, &mut reasons),
        TargetLanguage::Zh => {
            if !checks::contains_han(trimmed) {
                reasons.push("no Chinese characters in Chinese output".to_string());
            }
            if checks::repeated_han_phrase(source, trimmed)? {
                reasons.push("Chinese phrase repeated consecutively".to_string());
            }
        }
    }
    if finish_reason == Some("length") {
        reasons.push("output token limit reached before completion".to_string());
    }
    if has_leaked_prompt_instruction(source, trimmed) {
        reasons.push("translation contains leaked prompt instruction".to_string());
    }
    if checks::context_repeated(source, trimmed, context) {
        reasons.push("translation repeats a different previous source segment".to_string());
    }
    if target == TargetLanguage::En {
        english_term_and_negation_checks(source, trimmed, &mut reasons);
    }
    if reasons.is_empty() {
        Ok(())
    } else {
        Err(format!("Translation rejected: {}", reasons.join("; ")))
    }
}

fn english_fidelity_checks(source: &str, trimmed: &str, reasons: &mut Vec<String>) {
    let repeated = checks::repeated_numbers(source, trimmed);
    if !repeated.is_empty() {
        reasons.push(format!("unsupported repeated quantities: {}", repeated.join(", ")));
    }
    let added = checks::added_large_numbers(source, trimmed);
    if !added.is_empty() {
        reasons.push(format!("unsupported added amounts/years: {}", added.join(", ")));
    }
    let value_counts = checks::values_changed_to_item_counts(source, trimmed);
    if !value_counts.is_empty() {
        reasons.push(format!("goods value changed to item count: {}", value_counts.join(", ")));
    }
    if checks::changed_loan_repayment(source, trimmed) {
        reasons.push("explicit loan repayment lost or changed to borrowing".to_string());
    }
    let role_issues = checks::changed_explicit_roles(source, trimmed);
    if !role_issues.is_empty() {
        reasons.push(format!("explicit source roles changed: {}", role_issues.join(", ")));
    }
    if checks::untranslated_chinese(trimmed) {
        reasons.push("untranslated Chinese in English output".to_string());
    }
}

fn english_term_and_negation_checks(source: &str, trimmed: &str, reasons: &mut Vec<String>) {
    let term_loops = checks::repeated_source_terms(source, trimmed);
    if !term_loops.is_empty() {
        let terms: Vec<&str> = term_loops.iter().map(|item| item.term.as_str()).collect();
        reasons.push(format!("unsupported repeated source terms: {}", terms.join(", ")));
    }
    // 凭空否定按归一化后的源文判定（与旧 translation_source 一致）。
    let normalized_source = checks::normalize_translation_quantities(source);
    let negation = checks::added_negation(&normalized_source, trimmed);
    if !negation.is_empty() {
        reasons.push(format!("added negation absent from the source: {}", negation.join(", ")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_ok(source: &str, translation: &str) -> Result<(), String> {
        check(TargetLanguage::En, source, translation, None, &[])
    }

    #[test]
    fn chinese_output_requires_han_but_allows_latin_terms() {
        let zh = |s, t| check(TargetLanguage::Zh, s, t, None, &[]);
        assert!(zh("Good evening!", "晚上好！").is_ok());
        assert!(zh("Affirmative.", "是。").is_ok());
        assert!(zh("Use the GPU.", "使用 GPU。").is_ok());
        assert!(zh("Good evening!", "Hello!").unwrap_err().contains("no Chinese characters"));
        assert!(zh("Go!", "这是一句过度扩写且完全无关的长译文。").unwrap_err().contains("length ratio"));
    }

    #[test]
    fn chinese_output_preserves_source_numbers() {
        let zh = |s, t| check(TargetLanguage::Zh, s, t, None, &[]);
        for translation in ["买了 12 本书。", "买了十二本书。"] {
            assert!(zh("Bought 12 books.", translation).is_ok(), "{translation}");
        }
        assert!(zh("3 items cost 12,000.", "三件共一万二千元。").is_ok());
        for (source, translation) in [
            ("From 1990 to 2020.", "从 1990 年到二〇二〇年。"),
            ("3.50 in 2024", "二零二四年是三点五。"),
            ("Dial 111.", "请拨一一一。"),
            ("Meet at 5:30.", "五点三十分见。"),
            ("Costs 3 million yuan.", "价格是三百万元。"),
            ("Down to -5 degrees.", "降到零下五度。"),
            ("Down to -5 degrees.", "降到－５度。"),
            ("Pay 35,000 yuan.", "支付三点五万元。"),
        ] {
            assert_eq!(zh(source, translation), Ok(()), "{source} -> {translation}");
        }
        for (source, translation) in [
            ("Costs 3 million yuan.", "价格是三元。"),
            ("Down to -5 degrees.", "降到零上五度。"),
            ("Pay 3, then pay 3 again.", "支付三元。"),
        ] {
            assert!(zh(source, translation).unwrap_err().contains("required numerals missing"));
        }
        for translation in ["买了书。", "买了 112 本书。", "买了二十本书。"] {
            let err = zh("Bought 12 books.", translation).unwrap_err();
            assert!(err.contains("required numerals missing: 12"), "{err}");
        }
    }

    #[test]
    fn chinese_output_blocks_repetition_and_truncation() {
        for text in ["请等待等待等待。", "到了，到了，到了！"] {
            let err = check(TargetLanguage::Zh, "Please wait.", text, None, &[]).unwrap_err();
            assert!(err.contains("repeated"), "{err}");
        }
        let err = check(TargetLanguage::Zh, "Please wait.", "请稍候", Some("length"), &[]).unwrap_err();
        assert!(err.contains("token limit"), "{err}");
    }

    #[test]
    fn accepts_normal_translation() {
        assert!(check_ok("你好", "Hello.").is_ok());
        assert!(check_ok("今天天气不错", "The weather is nice today.").is_ok());
        // 明确数量逐字核对合格（五百 → 500）。
        assert!(check_ok("五百", "500").is_ok());
    }

    #[test]
    fn rejects_empty() {
        assert_eq!(check_ok("你好", "").unwrap_err(), "empty translation");
        assert_eq!(check_ok("你好", "   ").unwrap_err(), "empty translation");
    }

    #[test]
    fn rejects_untranslated() {
        assert_eq!(
            check_ok("你好", "你好").unwrap_err(),
            "translation identical to source"
        );
        // 仅首尾空白差异也算未翻译。
        assert!(check_ok("你好", " 你好 ").is_err());
        // 残留中文（非整句相同）由旧全套拦截。
        let err = check_ok("这个叫跑分", "This is called 跑分.").unwrap_err();
        assert!(err.contains("untranslated Chinese"), "{err}");
    }

    #[test]
    fn short_phrase_expansion_is_independent_of_punctuation() {
        assert!(check_ok("谢", "Thanks.").is_ok());
        assert!(check_ok("谢。", "Thanks.").is_ok());
        assert!(check_ok("谢", "Thank you.").is_ok());
        assert!(check_ok("显卡。", "Graphics card.").is_ok());
        assert!(check_ok("谢", "This is completely unrelated.").unwrap_err().contains("length ratio"));
    }

    #[test]
    fn rejects_punctuation_only_translation() {
        assert_eq!(
            check_ok("嗯。", "...").unwrap_err(),
            "translation has no alphanumeric content"
        );
        assert_eq!(
            check_ok("你好", ".").unwrap_err(),
            "translation has no alphanumeric content"
        );
    }

    #[test]
    fn rejects_length_anomaly() {
        // 2 字原文 → 13 字符译文恰为 6.50 边界放行，14 字符（7.00 > 6.5）拒绝。
        assert!(check_ok("你好", "abcdefghijklm").is_ok());
        let long = "abcdefghijklmn";
        assert!(check_ok("你好", long).unwrap_err().contains("length ratio"));
        // 20 字原文 → 1 字符译文：比值 < 0.1。
        let source = "一二三四五六七八九十一二三四五六七八九十";
        assert!(check_ok(source, "x").unwrap_err().contains("length ratio"));
    }

    #[test]
    fn rejects_excessive_repetition() {
        // 连续复读（>= 3 次）直接拦截。
        let repeated = "ok ok ok ok ok ok";
        assert!(check_ok("你好你好", repeated)
            .unwrap_err()
            .contains("word repeated"));
        // 大小写与首尾标点归一后仍拦实词复读。
        let punctuated = "Ok, ok. OK! ok? ok; ok.";
        assert!(check_ok("你好你好你好", punctuated)
            .unwrap_err()
            .contains("word repeated"));
        // 非连续出现：恰好 5 次合格，超过 5 次拒绝。
        let five_non_consecutive = "ok one ok two ok three ok four ok";
        assert!(check_ok("你好你好你好你好你好你好你好", five_non_consecutive).is_ok());
        let six_non_consecutive = "ok one ok two ok three ok four ok five ok";
        assert!(check_ok("你好你好你好你好你好你好你好你好你好", six_non_consecutive)
            .unwrap_err()
            .contains("word repeated more than"));
    }

    #[test]
    fn rejects_consecutive_stopword_repetition() {
        let source = "今天我们在办公室讨论了很久，最后决定按原计划继续推进。";
        for bad in [
            "The the the meeting starts soon.",
            "I, I, I think we should go.",
            "We talked and and and left.",
        ] {
            let err = check_ok(source, bad).unwrap_err();
            assert!(err.contains("consecutively"), "{bad} -> {err}");
        }
        // 合法英语语法中的 2 次连续虚词放行（如 that that）。
        assert!(check_ok(source, "He knew that that plan was solid.").is_ok());
    }

    #[test]
    fn accepts_long_sentence_with_frequent_english_stopwords() {
        let source = "今天上午我在办公室整理了桌面上的文件，顺便把窗边的台灯和门口的箱子都收拾好了。";
        let translation = "The manager checked the report on the desk in the office near the window by the door under the lamp.";
        // 包含 7 次非连续 "the"（含首字母大写 "The"），属于正常英文长句，不得误杀。
        assert!(check_ok(source, translation).is_ok());
    }

    #[test]
    fn rejects_missing_numerals() {
        let err = check_ok("要付12000元", "Pay 1,000.").unwrap_err();
        assert!(err.contains("required numerals missing"), "{err}");
        assert!(err.contains("12000"), "{err}");
    }

    #[test]
    fn rejects_added_large_amount() {
        let err = check_ok("大几千，700", "Over 70,000 and 700.").unwrap_err();
        assert!(err.contains("added amounts/years"), "{err}");
    }

    #[test]
    fn rejects_truncation_by_finish_reason() {
        let err = check(TargetLanguage::En, "你好。", "Hello and", Some("length"), &[]).unwrap_err();
        assert!(err.contains("token limit"), "{err}");
        // finish_reason=stop 不触发截断。
        assert!(check(TargetLanguage::En, "你好。", "Hello.", Some("stop"), &[]).is_ok());
    }

    #[test]
    fn rejects_added_negation() {
        // 源文足够长，先过长度比补充守卫，再由旧全套判凭空否定。
        let err = check_ok("然后我就下载了一点东西", "I downloaded a little bit, but it's not enough.")
            .unwrap_err();
        assert!(err.contains("added negation"), "{err}");
        assert!(check_ok("然后我就下载了一点东西", "I downloaded a little.").is_ok());
    }

    #[test]
    fn rejects_loan_repayment_change() {
        let err = check_ok("充值翻倍还贷款。", "Top up and double, then take out a loan.").unwrap_err();
        assert!(err.contains("loan repayment"), "{err}");
        assert!(check_ok("充值翻倍还贷款。", "Top up, double it and repay the loan.").is_ok());
    }

    #[test]
    fn rejects_value_as_item_count() {
        let err = check_ok("我的库存里有等值的商品38000多。", "My inventory has 38,000+ items.")
            .unwrap_err();
        assert!(err.contains("value changed to item count"), "{err}");
    }

    #[test]
    fn rejects_context_repeat() {
        let context = vec![ContextItem {
            source: "最后的结果一定是输".to_string(),
            translation: "The result is a loss.".to_string(),
        }];
        let err = check(TargetLanguage::En, "没有人能逃掉这个循环", "The result is a loss.", None, &context).unwrap_err();
        assert!(err.contains("repeats a different previous source"), "{err}");
    }

    #[test]
    fn combined_reasons_are_joined() {
        // 同时缺数字与残留中文：两条原因都用旧措辞合并。
        let err = check_ok("要付12000元", "Pay 跑分.").unwrap_err();
        assert!(err.starts_with("Translation rejected: "), "{err}");
        assert!(err.contains("required numerals missing"), "{err}");
        assert!(err.contains("untranslated Chinese"), "{err}");
    }

    #[test]
    fn consecutive_affirmative_repetition_allowed_only_when_source_repeats() {
        assert!(check_ok("对对对", "Yeah, yeah, yeah.").is_ok());
        assert!(check_ok("对，对，对", "Yeah, yeah, yeah.").is_ok());
        assert!(check_ok("Yes, yes.", "Yeah, yeah, yeah.").is_ok());
        assert!(check_ok("Yeah yeah", "Yes, yes, yes.").is_ok());
        assert!(check_ok("你好", "Yeah, yeah, yeah.")
            .unwrap_err()
            .contains("consecutively"));
        assert!(check_ok("Hello, I will go.", "Yes, yes, yes, I will go.")
            .unwrap_err()
            .contains("consecutively"));
        assert!(check_ok("Good, see you.", "Yeah, yeah, yeah.")
            .unwrap_err()
            .contains("consecutively"));
        assert!(check_ok("对对对", "Yeah, yeah, yeah, yeah.")
            .unwrap_err()
            .contains("consecutively"));
        assert!(check_ok("对对对", "The the the.")
            .unwrap_err()
            .contains("consecutively"));
    }

    #[test]
    fn rejects_leaked_hymt_prompt_instructions() {
        let source = "如果发现延迟交送并及时记录日志，请先确认今天的排期情况。";
        for leaked in [
            "Please confirm today's schedule. Based on the above information, here is the result.",
            "Translate the following text into English: Please confirm today's schedule.",
            "参考上面的信息，把下面的文本翻译为英文：请确认排期。",
        ] {
            let err = check(TargetLanguage::En, source, leaked, None, &[]).unwrap_err();
            assert!(
                err.contains("leaked prompt instruction"),
                "应拦截提示词泄漏：{leaked} -> {err}"
            );
        }
        for leaked in [
            "参考上面的信息：请确认今天的排期。",
            "把下面的文本翻译为中文：请确认今天的测试流程没有取消。",
            "将以下文本翻译为中文，注意只需要输出翻译后的结果：请确认今天的测试流程没有取消。",
            "注意只需要输出翻译后的结果：请确认今天的测试流程没有取消。",
            "不要额外解释：请确认今天的测试流程没有取消。",
            "注意不需要翻译上文：请确认今天的测试流程没有取消。",
        ] {
            let zh_err = check(
                TargetLanguage::Zh,
                "Please confirm today's schedule and record any delay in the log.",
                leaked,
                None,
                &[],
            )
            .unwrap_err();
            assert!(
                zh_err.contains("leaked prompt instruction"),
                "应拦截中文目标提示词泄漏：{leaked} -> {zh_err}"
            );
        }
    }

    #[test]
    fn leaked_prompt_check_exempts_phrases_present_in_source() {
        assert!(check(
            TargetLanguage::En,
            "请 translate the following text 这一段话。",
            "Please translate the following text in this paragraph.",
            None,
            &[],
        )
        .is_ok());
        assert!(check(
            TargetLanguage::Zh,
            "Please summarize the protocol documentation, 不要额外解释, just output the steps.",
            "请总结协议文档，不要额外解释，只输出步骤。",
            None,
            &[],
        )
        .is_ok());
        let err = check(
            TargetLanguage::Zh,
            "Please summarize the protocol documentation, 不要额外解释, just output the steps.",
            "把下面的文本翻译为中文：请总结协议文档，不要额外解释。",
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.contains("leaked prompt instruction"), "{err}");
    }
}