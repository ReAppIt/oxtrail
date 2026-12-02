//! Adapted from posthog-js's stack parser (@posthog/core, `src/error-tracking/parsers/index.ts`, MIT,
//! Copyright (c) 2022 PostHog (part of Hiberly Inc)): the exact repeated frame cycles PostHog's JavaScript SDKs fold.

use serde_json::Value;

/// The longest cycle PostHog's parser folds.
const MAX_CYCLE_LENGTH: usize = 10;
/// The most stack lines PostHog's parser reads; a longer stack is left as it is.
const MAX_FRAMES: usize = 1_000;

/// One kept copy of a cycle, by its position in the frames read innermost first.
#[derive(Clone, Copy)]
struct Cycle {
    start: usize,
    length: usize,
}

/// Folds `frames` (outermost first) as PostHog's parser folds the same stack: one copy of each exact
/// repeated cycle, no partial copies, and a stack that is one copy in a fixed rotation. Without the
/// parser's 50-frame limit, which Sentry's own parser applies before sending.
pub(crate) fn fold(frames: &mut Vec<Value>) {
    if frames.len() > MAX_FRAMES {
        return;
    }
    let mut read: Vec<Value> = Vec::with_capacity(frames.len());
    let mut cycles: Vec<Cycle> = Vec::new();
    for frame in frames.drain(..).rev() {
        read.push(frame);
        if let Some(cycle) = collapse(&mut read) {
            while cycles
                .last()
                .is_some_and(|previous| previous.start + previous.length > cycle.start)
            {
                cycles.pop();
            }
            cycles.push(cycle);
        }
    }
    if let Some(innermost) = cycles.first().copied() {
        let trimmed = innermost_partial_length(&read, innermost);
        read.drain(innermost.start - trimmed..innermost.start);
        for cycle in &mut cycles {
            cycle.start -= trimmed;
        }
    }
    for cycle in cycles.iter().rev() {
        trim_partial(&mut read, *cycle);
    }
    if cycles
        .iter()
        .any(|cycle| cycle.start == 0 && read.len() == cycle.length)
    {
        canonicalize_rotation(&mut read);
    }
    read.reverse();
    *frames = read;
}

fn is_same_frame(a: &Value, b: &Value) -> bool {
    ["filename", "function", "module", "lineno", "colno"]
        .iter()
        .all(|key| a.get(key) == b.get(key))
}

/// Drops the inner copy of a cycle that ends at the last frame, when one does.
fn collapse(frames: &mut Vec<Value>) -> Option<Cycle> {
    for length in 1..=MAX_CYCLE_LENGTH {
        let start = frames.len().checked_sub(2 * length)?;
        if (0..length)
            .all(|offset| is_same_frame(&frames[start + offset], &frames[start + length + offset]))
        {
            frames.drain(start..start + length);
            return Some(Cycle { start, length });
        }
    }
    None
}

fn innermost_partial_length(frames: &[Value], cycle: Cycle) -> usize {
    let mut start = cycle.start;
    while start > 0 && is_same_frame(&frames[start - 1], &frames[start - 1 + cycle.length]) {
        start -= 1;
    }
    cycle.start - start
}

fn partial_length(frames: &[Value], cycle: Cycle) -> usize {
    let copy_end = cycle.start + cycle.length;
    let mut end = copy_end;
    while end < frames.len() && is_same_frame(&frames[end], &frames[end - cycle.length]) {
        end += 1;
    }
    end - copy_end
}

/// Drops the partial copy after a kept one: at the outer end when it reaches it, else by rotating the copy.
fn trim_partial(frames: &mut Vec<Value>, cycle: Cycle) {
    let copy_end = cycle.start + cycle.length;
    let length = partial_length(frames, cycle);
    if length > 0 {
        let at = if copy_end + length == frames.len() {
            copy_end
        } else {
            cycle.start
        };
        frames.drain(at..at + length);
    }
}

/// Starts a stack that is one copy of a cycle at its smallest rotation, compared as JavaScript strings.
fn canonicalize_rotation(frames: &mut [Value]) {
    let keys: Vec<Vec<u16>> = frames.iter().map(rotation_key).collect();
    let mut first = 0;
    for candidate in 1..keys.len() {
        if is_smaller_rotation(&keys, candidate, first) {
            first = candidate;
        }
    }
    frames.rotate_left(first);
}

/// `${function}|${filename}|${lineno}|${colno}|${module}` in UTF-16, as JavaScript formats it.
fn rotation_key(frame: &Value) -> Vec<u16> {
    let part = |key: &str| match frame.get(key) {
        None => "undefined".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    ["function", "filename", "lineno", "colno", "module"]
        .map(part)
        .join("|")
        .encode_utf16()
        .collect()
}

fn is_smaller_rotation(keys: &[Vec<u16>], candidate: usize, best: usize) -> bool {
    for offset in 0..keys.len() {
        let left = &keys[(candidate + offset) % keys.len()];
        let right = &keys[(best + offset) % keys.len()];
        if left != right {
            return left < right;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A stack as the runtime lists it, innermost first: `(function, line, column)`.
    fn stack(lines: &[(&str, u64, u64)]) -> Vec<Value> {
        lines
            .iter()
            .rev()
            .map(|(function, line, column)| {
                json!({ "platform": "web:javascript", "filename": "https://posthog.com/app.js",
                    "function": function, "lineno": line, "colno": column })
            })
            .collect()
    }

    fn folded(lines: &[(&str, u64, u64)]) -> Vec<String> {
        let mut frames = stack(lines);
        fold(&mut frames);
        frames
            .iter()
            .map(|frame| format!("{}:{}", frame["function"].as_str().unwrap(), frame["colno"]))
            .collect()
    }

    fn names(lines: &[(&str, u64, u64)]) -> Vec<String> {
        folded(lines)
            .into_iter()
            .map(|name| name.split(':').next().unwrap().to_owned())
            .collect()
    }

    fn recursion(cycle: &[&'static str], repeats: usize) -> Vec<(&'static str, u64, u64)> {
        (0..repeats)
            .flat_map(|_| {
                cycle
                    .iter()
                    .enumerate()
                    .map(|(index, function)| (*function, index as u64 + 1, 10))
            })
            .collect()
    }

    fn overflow(
        cycle: &[&'static str],
        repeats: usize,
        drop: usize,
    ) -> Vec<(&'static str, u64, u64)> {
        let mut lines = recursion(cycle, repeats).split_off(drop);
        lines.extend([("handleClick", 90, 10), ("main", 91, 10)]);
        lines
    }

    // The cases below are posthog-js's own (`parsers/index.spec.ts`), on frames rather than stack text.
    #[test]
    fn keeps_one_copy_of_a_cycle() {
        assert_eq!(
            names(&overflow(&["a", "b"], 30, 0)),
            ["main", "handleClick", "b", "a"]
        );
        assert_eq!(
            names(&overflow(&["a"], 60, 0)),
            ["main", "handleClick", "a"]
        );
    }

    #[test]
    fn gives_the_same_frames_wherever_the_runtime_cut() {
        let pair = names(&overflow(&["a", "b"], 30, 0));
        assert_eq!(names(&overflow(&["a", "b"], 30, 1)), pair);
        let triple = names(&overflow(&["a", "b", "c"], 30, 0));
        assert_eq!(names(&overflow(&["a", "b", "c"], 30, 1)), triple);
        assert_eq!(names(&overflow(&["a", "b", "c"], 30, 2)), triple);
        let only = |drop: usize| names(&recursion(&["a", "b"], 40).split_off(drop));
        assert_eq!(only(1), only(0));
    }

    #[test]
    fn keeps_a_second_repeated_section() {
        let with_outer = |drop: usize| {
            let mut lines = recursion(&["a", "b"], 30).split_off(drop);
            lines.extend([
                ("handleClick", 90, 10),
                ("walk", 91, 10),
                ("walk", 91, 10),
                ("main", 92, 10),
            ]);
            names(&lines)
        };
        assert_eq!(with_outer(0), ["main", "walk", "handleClick", "b", "a"]);
        assert_eq!(with_outer(1), with_outer(0));
    }

    #[test]
    fn a_cycle_that_repeats_a_call_site_keeps_one_rotation() {
        let cycle = [("a", 1, 10), ("b", 2, 10), ("a", 1, 20), ("c", 4, 10)];
        let lines: Vec<_> = (0..30).flat_map(|_| cycle).collect();
        let from_cut = |drop: usize| names(&lines[drop..]);
        assert_eq!(from_cut(0), ["c", "a", "b", "a"]);
        for drop in 1..4 {
            assert_eq!(from_cut(drop), from_cut(0));
        }
        let columns = [("a", 1, 10), ("b", 1, 20), ("a", 1, 30), ("b", 1, 40)];
        let lines: Vec<_> = (0..30).flat_map(|_| columns).collect();
        assert_eq!(folded(&lines), ["b:40", "a:30", "b:20", "a:10"]);
        assert_eq!(folded(&lines[1..]), folded(&lines));
    }

    #[test]
    fn keeps_distinct_throw_locations_and_unrepeated_frames() {
        let minified = [
            ("i", 1, 310),
            ("t", 1, 4821),
            ("t", 1, 9137),
            ("r", 1, 2210),
            ("onClick", 1, 640),
        ];
        assert_eq!(
            folded(&minified),
            ["onClick:640", "r:2210", "t:9137", "t:4821", "i:310"]
        );
        let mut lines = vec![("a", 1, 4)];
        lines.extend(recursion(&["a", "b"], 3).split_off(1));
        lines.push(("handleClick", 90, 10));
        assert_eq!(folded(&lines), ["handleClick:10", "b:10", "a:10", "a:4"]);
        let partial = [("a", 1, 10), ("b", 2, 10), ("a", 1, 10), ("main", 91, 10)];
        assert_eq!(names(&partial), ["main", "a", "b", "a"]);
    }

    #[test]
    fn a_later_collapse_replaces_the_records_it_covers() {
        let subsumed = [
            ("a", 1, 10),
            ("b", 2, 10),
            ("a", 1, 10),
            ("a", 1, 10),
            ("b", 2, 10),
        ];
        assert_eq!(names(&subsumed), ["b", "a"]);
        let disjoint = [
            ("inner", 90, 10),
            ("inner", 90, 10),
            ("a", 1, 10),
            ("b", 2, 10),
            ("a", 1, 10),
            ("a", 1, 10),
            ("b", 2, 10),
            ("outer", 91, 10),
            ("outer", 91, 10),
        ];
        assert_eq!(names(&disjoint), ["outer", "b", "a", "inner"]);
    }

    /// Every group leaves a partial copy to trim: the most work a stack can ask for.
    #[test]
    fn long_stacks_stay_cheap() {
        let groups = |count: u64| -> Vec<(&str, u64, u64)> {
            (0..count)
                .flat_map(|group| {
                    [
                        ("a", group, 1),
                        ("b", group, 2),
                        ("a", group, 1),
                        ("b", group, 2),
                        ("a", group, 1),
                    ]
                })
                .collect()
        };
        let started = std::time::Instant::now();
        assert_eq!(names(&groups(200)).len(), 400);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let mut long = stack(&groups(201));
        fold(&mut long);
        assert_eq!(long.len(), 1_005);
    }
}
