//! Grouping recognized words into caption cues: short lines that break where the speaker
//! does (a sentence end or a pause), never run too long to read, and stay up long enough to
//! be read.

/// A recognized word and when it was spoken (seconds from the start of the audio). A word
/// that continues the previous one (punctuation, or the rest of a split word) has no leading
/// space, as whisper reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

/// One caption: a line of text and when it is on screen (seconds).
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// A cue's longest line in characters (subtitle guidelines put a line at about 42).
pub const MAX_CHARS: usize = 42;
/// The same for Chinese, Japanese and Korean, whose characters are about twice as wide.
pub const MAX_CJK_CHARS: usize = 22;
/// A cue never covers more speech than this (seconds).
pub const MAX_SECS: f64 = 5.0;
/// A pause this long between words starts a new cue (seconds).
pub const PAUSE_SECS: f64 = 0.6;
/// A short cue stays up at least this long, when the next one leaves room (seconds).
pub const MIN_SECS: f64 = 1.0;

/// Whether `c` is written without spaces around it: Chinese, Japanese and their punctuation.
fn unspaced(c: char) -> bool {
    matches!(u32::from(c), 0x2E80..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFF60)
}

fn wide(c: char) -> bool {
    unspaced(c) || matches!(u32::from(c), 0x1100..=0x11FF | 0xAC00..=0xD7AF)
}

fn punctuation(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | '!' | '?' | ':' | ';' | '。' | '，' | '！' | '？'
    )
}

/// Group words, in order, into cues.
#[must_use]
pub fn group(words: &[Word]) -> Vec<Cue> {
    let mut cues: Vec<Cue> = Vec::new();
    let mut words = words.iter().peekable();
    while let Some(w) = words.next() {
        let mut text = std::borrow::Cow::from(w.text.trim());
        if text.is_empty() {
            continue;
        }
        // Count trailing punctuation with its word before deciding where to wrap.
        let mut end = w.end;
        if let Some(next) =
            words.next_if(|n| n.text.chars().count() == 1 && n.text.chars().all(punctuation))
        {
            text.to_mut().push_str(&next.text);
            end = end.max(next.end);
        }

        let wide_word = text.chars().any(wide);
        let limit = if wide_word { MAX_CJK_CHARS } else { MAX_CHARS };
        let separate = text.chars().next().is_some_and(unspaced);
        let spaced = !separate && w.text.starts_with(char::is_whitespace);
        let continuation = !separate && !spaced;
        let count = text.chars().count();
        let duration = (end - w.start).max(0.0);
        // A single long identifier may itself span several cues.
        let per_cue = ((MAX_SECS / duration * count as f64) as usize).clamp(1, limit);
        let mut rest = text.as_ref();
        let mut used = 0;
        while used < count {
            let mut take = (count - used).min(per_cue);
            if take > 1 && count - used == take + 1 && rest.ends_with(punctuation) {
                take -= 1;
            }
            let cut = rest.char_indices().nth(take).map_or(rest.len(), |(i, _)| i);
            let (part, tail) = rest.split_at(cut);
            let start = w.start + duration * used as f64 / count as f64;
            let stop =
                (w.start + duration * (used + take) as f64 / count as f64).min(start + MAX_SECS);
            let space = spaced && used == 0;
            used += take;
            rest = tail;
            if let Some(c) = cues.last_mut() {
                let limit = if c.text.chars().any(wide) {
                    MAX_CJK_CHARS
                } else {
                    limit
                };
                let len = c.text.chars().count() + usize::from(space) + take;
                let sentence_ended = c.text.ends_with(['.', '?', '!', '。', '？', '！']);
                let paused = start - c.end >= PAUSE_SECS;
                if len <= limit
                    && stop - c.start <= MAX_SECS
                    && (continuation || (!sentence_ended && !paused))
                {
                    if space {
                        c.text.push(' ');
                    }
                    c.text.push_str(part);
                    c.end = c.end.max(stop);
                    continue;
                }
            }
            cues.push(Cue {
                start,
                end: stop,
                text: part.to_string(),
            });
        }
    }
    hold(&mut cues);
    cues
}

/// Keep each cue up for at least [`MIN_SECS`], without running into the next one.
fn hold(cues: &mut [Cue]) {
    let next_starts: Vec<f64> = cues.iter().skip(1).map(|c| c.start).collect();
    let limits = next_starts.into_iter().chain([f64::INFINITY]);
    for (c, limit) in cues.iter_mut().zip(limits) {
        if c.end - c.start < MIN_SECS {
            c.end = (c.start + MIN_SECS).min(limit).max(c.end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, start: f64, end: f64) -> Word {
        Word {
            text: text.to_string(),
            start,
            end,
        }
    }

    fn texts(cues: &[Cue]) -> Vec<&str> {
        cues.iter().map(|c| c.text.as_str()).collect()
    }

    #[test]
    fn korean_keeps_spaces_and_uses_the_wide_limit() {
        let word = "한글";
        let words: Vec<_> = (0..12).map(|_| w(&format!(" {word}"), 0.0, 0.1)).collect();
        let cues = group(&words);
        assert!(cues.len() > 1);
        assert!(cues[0].text.contains(' '));
        assert!(cues.iter().all(|c| c.text.chars().count() <= MAX_CJK_CHARS));
    }

    #[test]
    fn continuations_obey_both_limits_and_keep_punctuation() {
        let id = "a".repeat(MAX_CHARS * 2);
        let cues = group(&[w(&id, 0.0, 2.0), w(",", 2.0, 2.1), w("tail", 2.1, 7.5)]);
        assert_eq!(texts(&cues).concat(), format!("{id},tail"));
        assert!(cues.iter().all(|c| c.text.chars().count() <= MAX_CHARS));
        assert!(cues.iter().all(|c| c.end - c.start <= MAX_SECS));
        assert!(!texts(&cues).contains(&","));
    }

    #[test]
    fn chinese_splits_into_cues_of_a_readable_length() {
        // Whisper's Chinese tokens have no spaces, and a sentence end is a full-width stop.
        let words: Vec<Word> = (0..40)
            .map(|i| {
                let t = f64::from(i) * 0.2;
                let text = if i == 7 { "。" } else { "字" };
                w(text, t, t + 0.2)
            })
            .collect();
        let cues = group(&words);
        assert!(cues.len() >= 3, "{cues:?}");
        assert!(cues.iter().all(|c| c.text.chars().count() <= MAX_CJK_CHARS));
        assert!(cues.iter().all(|c| !c.text.contains(' ')));
        assert!(cues[0].text.ends_with('。'), "{cues:?}");
    }

    #[test]
    fn words_join_into_one_cue() {
        let words = [
            w(" Hello", 0.0, 0.4),
            w(" there", 0.4, 0.8),
            w(",", 0.8, 0.8),
        ];
        let cues = group(&words);
        assert_eq!(texts(&cues), ["Hello there,"]);
        assert_eq!(cues[0].start, 0.0);
        // Held to the minimum on-screen time.
        assert_eq!(cues[0].end, MIN_SECS);
    }

    #[test]
    fn a_sentence_end_or_a_pause_starts_a_new_cue() {
        let cues = group(&[
            w(" Click", 0.0, 0.3),
            w(" Save.", 0.3, 0.7),
            w(" Then", 0.8, 1.0),
            w(" wait", 1.0, 1.3),
            w(" here", 2.2, 2.5),
        ]);
        assert_eq!(texts(&cues), ["Click Save.", "Then wait", "here"]);
    }

    #[test]
    fn long_speech_is_split_at_the_line_limit() {
        let words: Vec<Word> = (0..30)
            .map(|i| w(" word", f64::from(i) * 0.2, f64::from(i) * 0.2 + 0.2))
            .collect();
        let cues = group(&words);
        assert!(cues.len() > 1);
        for c in &cues {
            assert!(c.text.chars().count() <= MAX_CHARS, "{:?}", c.text);
            assert!(c.end - c.start <= MAX_SECS + 1e-9);
        }
        // Nothing is lost or reordered.
        let all: Vec<&str> = cues.iter().flat_map(|c| c.text.split(' ')).collect();
        assert_eq!(all.len(), 30);
    }

    #[test]
    fn a_short_cue_is_held_but_never_overlaps_the_next() {
        let cues = group(&[w(" Yes.", 0.0, 0.2), w(" No.", 0.5, 0.7)]);
        assert_eq!(cues[0].end, 0.5);
        assert_eq!(cues[1].end, 0.5 + MIN_SECS);
    }

    #[test]
    fn blank_words_are_skipped() {
        let cues = group(&[w(" ", 0.0, 0.1), w("", 0.1, 0.2)]);
        assert!(cues.is_empty());
    }
}
