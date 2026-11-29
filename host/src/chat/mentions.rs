//! 入库时固定提及身份；屏蔽扫描保留原文的字节位置，不依赖显示层 Markdown。

use crate::store::BotConfig;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Mention {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub start: usize,
    pub end: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_file: Option<super::workspace_files::Reference>,
}

/// UTF-16 边界转为字节边界；代理对内部不是合法边界。
pub fn byte_offset(text: &str, offset: usize) -> Option<usize> {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units == offset {
            return Some(byte);
        }
        units += ch.len_utf16();
    }
    (units == offset).then_some(text.len())
}

/// 在原文校验绑定，再与 host 裁剪同步换算区间；不依赖当前显示名。
pub fn checked(text: &str, mentions: &[Mention], members: &[String]) -> Result<Vec<Mention>> {
    let mut ordered = mentions.to_vec();
    ordered.sort_by_key(|m| m.start);
    let leading = text.len() - text.trim_start().len();
    let shift = text[..leading].encode_utf16().count();
    let trimmed_end = text.trim_end().len();
    let mut previous = 0;
    for m in &mut ordered {
        let start = byte_offset(text, m.start);
        let end = byte_offset(text, m.end);
        ensure!(m.start < m.end && m.start >= previous, "提及范围失效，请重新选择成员");
        let (Some(start), Some(end)) = (start, end) else { bail!("提及范围失效，请重新选择成员") };
        ensure!(
            text[start..end].starts_with('@') && start >= leading && end <= trimmed_end,
            "提及范围失效，请重新选择成员"
        );
        // 只接受一种身份。文件没有 botId，旧 Host 会拒绝请求而非降级成成员提及。
        match (&m.bot_id, &m.workspace_file) {
            (Some(id), None) => ensure!(members.contains(id), "提及成员已不在群内，请重新选择成员"),
            (None, Some(_)) => {}
            _ => bail!("Invalid mention identity. Choose it again."),
        }
        previous = m.end;
        m.start -= shift;
        m.end -= shift;
    }
    Ok(ordered)
}

/// 保留未被编辑的成员和文件身份，改过的 @ 交给正常名称路由重新解析。
pub(crate) fn after_edit(old: &str, new: &str, bindings: Vec<Mention>, members: &[BotConfig]) -> Vec<Mention> {
    if old == new || bindings.is_empty() {
        return bindings;
    }
    // 以 UTF-16 为偏移对齐首尾；编辑两侧时，用正文中唯一存活的原标签定位中间引用。
    let old_units: Vec<u16> = old.encode_utf16().collect();
    let new_units: Vec<u16> = new.encode_utf16().collect();
    let prefix = old_units.iter().zip(&new_units).take_while(|(a, b)| a == b).count();
    let suffix =
        old_units[prefix..].iter().rev().zip(new_units[prefix..].iter().rev()).take_while(|(a, b)| a == b).count();
    let old_mask = masked(old);
    let new_mask = masked(new);
    bindings
        .into_iter()
        // 只信任合法范围和可明确定位的片段；重名成员已经选择的身份随原标签保留。
        .filter_map(|mut binding| {
            let old_from = byte_offset(old, binding.start)?;
            let old_to = byte_offset(old, binding.end)?;
            let label = old.get(old_from..old_to)?;
            if binding.end > prefix {
                if binding.start >= old_units.len() - suffix {
                    binding.start = new_units.len() - (old_units.len() - binding.start);
                    binding.end = new_units.len() - (old_units.len() - binding.end);
                } else {
                    let at = unique_tag(old, new, label)?;
                    binding.start = new[..at].encode_utf16().count();
                    binding.end = binding.start + label.encode_utf16().count();
                }
            }
            let from = byte_offset(new, binding.start)?;
            let to = byte_offset(new, binding.end)?;
            if !same_tag_context((old, old_from, old_to), (new, from, to))
                || (new_mask.get(from) == Some(&true) && old_mask.get(old_from) != Some(&true))
                || (binding.bot_id.is_some() && extends_member_name((old, old_from, old_to), (new, from, to), members))
                || (binding.workspace_file.is_some() && !file_suffix(old, old_to) && file_suffix(new, to))
            {
                return None;
            }
            Some(binding)
        })
        .collect()
}

/// 两侧同时修改时，重复标签的位置不能仅凭文本猜测。
fn unique_tag(old: &str, new: &str, label: &str) -> Option<usize> {
    if label.is_empty() || old.match_indices(label).nth(1).is_some() {
        return None;
    }
    let mut matches = new.match_indices(label);
    let (at, _) = matches.next()?;
    matches.next().is_none().then_some(at)
}

/// 按普通 @ 路由的词边界处理，邻接汉字可作为自然语言正文。
fn same_tag_context(
    (old, old_start, old_end): (&str, usize, usize),
    (new, new_start, new_end): (&str, usize, usize),
) -> bool {
    let previous = new[..new_start].chars().next_back();
    let next = new[new_end..].chars().next();
    (previous == old[..old_start].chars().next_back() || !previous.is_some_and(handle_char))
        && (next == old[old_end..].chars().next() || !next.is_some_and(handle_char))
}

/// 文件名追加扩展名或后缀表示更换了引用，句末标点不属于文件名。
fn file_suffix(text: &str, end: usize) -> bool {
    let mut tail = text[end..].chars();
    tail.next().is_some_and(|ch| matches!(ch, '.' | '-' | '/'))
        && tail.next().is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
}

/// 多词成员名可能跨过保留的词间空格；新增的完整名字优先于原来的短名。
fn extends_member_name(
    (old, old_start, old_end): (&str, usize, usize),
    (new, new_start, new_end): (&str, usize, usize),
    members: &[BotConfig],
) -> bool {
    members.iter().any(|member| {
        let name = member.name.trim();
        matching_end(new, new_start + 1, name).is_some_and(|end| end > new_end)
            && matching_end(old, old_start + 1, name).is_none_or(|end| end <= old_end)
    })
}

/// 标记代码、引用、链接和邮箱；只标记字节，不重排或改写原文。
fn masked(text: &str) -> Vec<bool> {
    let bytes = text.as_bytes();
    let mut mask = vec![false; bytes.len()];
    let mut fence: Option<(u8, usize)> = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let stripped = line.trim_start_matches(' ');
        let spaces = line.len() - stripped.len();
        let marker = stripped.as_bytes().first().copied().unwrap_or(0);
        let count = stripped.bytes().take_while(|b| *b == marker).count();
        if let Some((kind, length)) = fence {
            mask[offset..offset + line.len()].fill(true);
            if spaces <= 3 && marker == kind && count >= length && stripped[count..].trim().is_empty() {
                fence = None;
            }
        } else if spaces <= 3 && matches!(marker, b'`' | b'~') && count >= 3 {
            fence = Some((marker, count));
            mask[offset..offset + line.len()].fill(true);
        } else if spaces >= 4 || line.starts_with('\t') || stripped.starts_with('>') {
            mask[offset..offset + line.len()].fill(true);
        }
        offset += line.len();
    }
    let mut i = 0;
    while i < bytes.len() {
        if mask[i] || bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let length = bytes[i..].iter().take_while(|b| **b == b'`').count();
        let mut j = i + length;
        let mut closing = None;
        while j < bytes.len() {
            if mask[j] {
                break;
            }
            if bytes[j] != b'`' {
                j += 1;
                continue;
            }
            let run = bytes[j..].iter().take_while(|b| **b == b'`').count();
            if run == length {
                closing = Some(j + run);
                break;
            }
            j += run;
        }
        if let Some(end) = closing {
            mask[i..end].fill(true);
            i = end;
        } else {
            i += length;
        }
    }
    // URL 和邮箱按空白分隔的词屏蔽，保留紧邻中文的原始偏移。
    for (start, word) in words(text) {
        let lower = word.to_ascii_lowercase();
        let link = lower.find("http://").or_else(|| lower.find("https://")).or_else(|| lower.find("www."));
        if let Some(at) = link {
            mask[start + at..start + word.len()].fill(true);
        }
        if let Some(at) = word.find('@') {
            let local = &word[..at];
            let domain = &word[at + 1..];
            if local.chars().last().is_some_and(|c| c.is_ascii_alphanumeric() || ".%_+-".contains(c))
                && domain.contains('.')
                && domain.starts_with(|c: char| c.is_ascii_alphanumeric())
            {
                mask[start..start + word.len()].fill(true);
            }
        }
        if word.starts_with('<') && word.ends_with('>') && word.contains(':') {
            mask[start..start + word.len()].fill(true);
        }
    }
    mask
}

/// 按原字节位置遍历非空白词，供链接屏蔽使用。
fn words(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(from) = start.take() {
                out.push((from, &text[from..i]));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(from) = start {
        out.push((from, &text[from..]));
    }
    out
}

/// ASCII 字母、数字和下划线可连接普通的 @ 名称。
fn handle_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// 匹配名称时使用原始字符串的字符边界，避免 Unicode 小写扩展改变字节偏移。
fn matching_end(text: &str, start: usize, handle: &str) -> Option<usize> {
    let wanted = handle.to_lowercase();
    for end in text[start..].char_indices().map(|(i, ch)| start + i + ch.len_utf8()) {
        let candidate = text[start..end].to_lowercase();
        if candidate == wanted {
            return text[end..].chars().next().is_none_or(|ch| !handle_char(ch)).then_some(end);
        }
        if candidate.len() > wanted.len() {
            break;
        }
    }
    None
}

/// 结构化片段按 ID 路由，其余正文接受唯一名称；未知 @ 是普通文本。
#[cfg(test)]
pub fn targets(text: &str, mentions: &[Mention], members: &[BotConfig], quoted: Option<&str>) -> Result<Vec<String>> {
    Ok(route(text, mentions, members, quoted)?.0)
}

/// 同时返回派工目标和直接 @ 的成员；广播与引用只影响派工。
pub(crate) fn route(
    text: &str,
    mentions: &[Mention],
    members: &[BotConfig],
    quoted: Option<&str>,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut mask = masked(text);
    let mut targets: Vec<String> = Vec::new();
    for m in mentions {
        // 成员可能在输入校验后离群，显式提及失效时不能改发给默认接收人。
        if let Some(id) = &m.bot_id {
            ensure!(members.iter().any(|member| &member.id == id), "提及成员已不在群内，请重新选择成员");
        }
        let range: Range<usize> = byte_offset(text, m.start).ok_or_else(|| anyhow::anyhow!("invalid mention"))?
            ..byte_offset(text, m.end).ok_or_else(|| anyhow::anyhow!("invalid mention"))?;
        mask[range].fill(true);
        // 文件引用占据文本范围，但不会把文件来源 Bot 加到派工目标。
        if let Some(id) = &m.bot_id
            && !targets.contains(id)
        {
            targets.push(id.clone());
        }
    }
    let mut broadcast = false;
    // 广播标记独立保存，避免把广播解析成对每位成员的引导。
    for (at, _) in text.match_indices('@') {
        if mask[at] {
            continue;
        }
        if at > 0 && text[..at].chars().next_back().is_some_and(handle_char) {
            continue;
        }
        let start = at + 1;
        if matching_end(text, start, "all").is_some() || matching_end(text, start, "everyone").is_some() {
            broadcast = true;
            continue;
        }
        let mut exact = Vec::new();
        let mut aliases = Vec::new();
        for member in members {
            let name = member.name.trim();
            if let Some(end) = matching_end(text, start, name).filter(|end| !mask[at..*end].iter().any(|b| *b)) {
                exact.push((end, &member.id));
            }
            for alias in [
                name.split_whitespace().collect::<String>(),
                name.split_whitespace().next().unwrap_or_default().to_owned(),
            ] {
                if !alias.is_empty()
                    && let Some(end) =
                        matching_end(text, start, &alias).filter(|end| !mask[at..*end].iter().any(|b| *b))
                {
                    aliases.push((end, &member.id));
                }
            }
        }
        let candidates = if exact.is_empty() { aliases } else { exact };
        let longest = candidates.iter().map(|(end, _)| *end).max();
        let mut ids: Vec<&String> =
            candidates.into_iter().filter(|(end, _)| Some(*end) == longest).map(|(_, id)| id).collect();
        ids.sort();
        ids.dedup();
        ensure!(ids.len() <= 1, "提及名称有歧义，请重新选择成员");
        if let Some(id) = ids.first() {
            targets.push((*id).clone());
        }
    }
    let direct = members.iter().filter(|m| targets.contains(&m.id)).map(|m| m.id.clone()).collect();
    if let Some(id) = quoted.filter(|id| members.iter().any(|m| m.id == *id)) {
        targets.push(id.to_owned());
    }
    if broadcast {
        targets.extend(members.iter().map(|m| m.id.clone()));
    }
    // 保持成员名单顺序，重复文字或结构化提及只形成一条派发。
    Ok((members.iter().filter(|m| targets.contains(&m.id)).map(|m| m.id.clone()).collect(), direct))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非路由内容内的 @ 不能创建任务，围栏长度和内联反引号必须配对。
    #[test]
    fn code_quotes_links_and_mail_are_not_assignments() {
        let text = "````rust\n```\n@A\n````\n~~~text\n@A\n~~~\n`` @A ` x ``\n    @A\n\t@A\n> @A\n>> @A\n<https://x/@A> www.x/@A a@host.tld";
        let mask = masked(text);
        for (at, _) in text.match_indices('@') {
            assert!(mask[at], "unmasked at {at}");
        }
        assert!(!masked("@all")[0]);
    }

    /// 同时改动提及两侧时，唯一旧标签仍保留身份和正确的 UTF-16 偏移。
    #[test]
    fn edits_on_both_sides_keep_the_original_identity() {
        let bound = Mention { bot_id: Some("selected".into()), start: 2, end: 5, workspace_file: None };
        let file = Mention {
            bot_id: None,
            start: 11,
            end: 19,
            workspace_file: Some(super::super::workspace_files::Reference {
                workspace: "ws".into(),
                path: "spec.md".into(),
            }),
        };
        let mentions = after_edit(
            "先 @旧名 查阅文档 @spec.md 再回信",
            "马上 😀 @旧名 查阅文档 @spec.md 然后派工",
            vec![bound, file],
            &[],
        );
        assert_eq!(mentions.len(), 2);
        assert_eq!(mentions[0].bot_id.as_deref(), Some("selected"));
        assert_eq!((mentions[0].start, mentions[0].end), (6, 9));
        assert_eq!(mentions[1].workspace_file.as_ref().unwrap().path, "spec.md");
        assert_eq!((mentions[1].start, mentions[1].end), (15, 23));
    }

    /// 中文相邻正文可编辑，文件名追加扩展名时则解除旧引用。
    #[test]
    fn adjacent_chinese_prose_and_filename_extensions_are_distinguished() {
        let bot = Mention { bot_id: Some("selected".into()), start: 1, end: 4, workspace_file: None };
        let kept = after_edit("请@旧名执行", "让@旧名核对", vec![bot], &[]);
        assert_eq!(kept[0].bot_id.as_deref(), Some("selected"));
        let file = Mention {
            bot_id: None,
            start: 0,
            end: 8,
            workspace_file: Some(super::super::workspace_files::Reference {
                workspace: "ws".into(),
                path: "spec.md".into(),
            }),
        };
        assert_eq!(after_edit("@spec.md wait", "@spec.md.bak wait", vec![file], &[]), Vec::<Mention>::new());
    }

    /// 添加带空格的全名时，短名的旧绑定不能遮住新接收人。
    #[test]
    fn extending_the_name_releases_the_short_binding() {
        let bound = Mention { bot_id: Some("short".into()), start: 0, end: 6, workspace_file: None };
        let member: BotConfig = serde_json::from_value(
            serde_json::json!({"id":"long","name":"Alice Chen","backend":"claude","cwd":"/tmp"}),
        )
        .unwrap();
        assert_eq!(after_edit("@Alice wait", "@Alice Chen wait", vec![bound], &[member]), Vec::<Mention>::new());
    }

    /// UTF-16 校验拒绝切断代理对，并与正文裁剪同步换算。
    #[test]
    fn unicode_ranges_survive_trim_and_rename() {
        let m = Mention { bot_id: Some("a".into()), start: 4, end: 7, workspace_file: None };
        let normalized = checked("  😀@旧名  ", &[m], &["a".into()]).unwrap();
        assert_eq!(normalized[0].start, 2);
        assert_eq!(normalized[0].end, 5);
        assert_eq!(byte_offset("😀", 1), None);
        assert!(
            checked("@A", &[Mention { bot_id: Some("gone".into()), start: 0, end: 2, workspace_file: None }], &[])
                .is_err()
        );
    }
}
