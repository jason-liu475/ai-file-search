use std::borrow::Cow;

pub(super) const FILTER_BYTES: usize = 4096;
const MAX_TESTS: usize = 32;

// ASCII is folded as it enters the rolling window. Non-ASCII needs the entire
// string: lowercase can expand one character or depend on its neighbours.
fn lower_unicode(value: &str) -> Cow<'_, str> {
    if value.is_ascii() {
        Cow::Borrowed(value)
    } else {
        Cow::Owned(value.to_lowercase())
    }
}

fn push(window: u64, byte: u8) -> u64 {
    (window << 8) | u64::from(byte.to_ascii_lowercase())
}

// On disk: byte runs, then separate bit ranges for pairs, triples and
// six-byte windows. The newest byte is least significant, independent of CPU
// endianness. Collisions within a range only add candidates.
fn slot(window: u64, width: usize) -> usize {
    let (word, start, end) = match width {
        2 => (window & 0xffff, 2048, 6144),
        3 => (window & 0xff_ffff, 6144, 16_384),
        6 => (window & 0xffff_ffff_ffff, 16_384, FILTER_BYTES * 8),
        _ => unreachable!(),
    };
    let hash = (word.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 48) as usize;
    start + ((hash * (end - start)) >> 16)
}

pub(super) struct Filter([u8; FILTER_BYTES]);

impl Filter {
    pub(super) fn new() -> Self {
        Self([0; FILTER_BYTES])
    }

    pub(super) fn insert(&mut self, name: &str) {
        let mut window = 0;
        let mut previous = 0;
        let mut run = 0_u8;
        for (i, byte) in lower_unicode(name).bytes().enumerate() {
            window = push(window, byte);
            // Bit n records at least n + 1 consecutive copies (up to eight).
            let current = (window & 0xff) as usize;
            run = if current == previous {
                (run << 1) | 1
            } else {
                1
            };
            self.0[current] |= run;
            previous = current;
            if i >= 1 {
                self.set(slot(window, 2));
            }
            if i >= 2 {
                self.set(slot(window, 3));
            }
            if i >= 5 {
                self.set(slot(window, 6));
            }
        }
    }

    fn set(&mut self, bit: usize) {
        self.0[bit / 8] |= 1 << (bit % 8);
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

pub(super) struct Probe {
    tests: [(u16, u8); MAX_TESTS],
    len: usize,
}

impl Probe {
    pub(super) fn new(query: &str) -> Self {
        let mut probe = Self {
            tests: [(0, 0); MAX_TESTS],
            len: 0,
        };
        let lower = lower_unicode(query);
        let bytes = lower.as_bytes();
        // Check long interior windows first: extensions and prefixes are often
        // shared. Sampling is safe because every window of a match was inserted.
        let widths = if bytes.len() >= 6 { [6, 3] } else { [3, 2] };
        for width in widths {
            let count = bytes.windows(width).len();
            if count == 0 {
                continue;
            }
            let mid = count / 2;
            let step = count.div_ceil(MAX_TESTS);
            for start in (mid..count).chain(0..mid).step_by(step) {
                let window = bytes[start..start + width].iter().copied().fold(0, push);
                probe.add(slot(window, width));
                if probe.len == MAX_TESTS {
                    return probe;
                }
            }
        }
        // Repeated windows collapse to a single bit, e.g. "999" in "99999".
        for run in bytes.chunk_by(u8::eq_ignore_ascii_case).take(MAX_TESTS) {
            if bytes.len() <= 2 || run.len() > 3 {
                probe.add(usize::from(run[0].to_ascii_lowercase()) * 8 + run.len().min(8) - 1);
                if probe.len == MAX_TESTS {
                    break;
                }
            }
        }
        probe
    }

    fn add(&mut self, bit: usize) {
        let test = (u16::try_from(bit / 8).unwrap(), 1 << (bit % 8));
        if !self.tests[..self.len].contains(&test) {
            self.tests[self.len] = test;
            self.len += 1;
        }
    }

    pub(super) fn may_match(&self, bytes: &[u8]) -> bool {
        debug_assert_eq!(bytes.len(), FILTER_BYTES);
        self.tests[..self.len]
            .iter()
            .all(|&(offset, mask)| bytes[usize::from(offset)] & mask != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::{FILTER_BYTES, Filter, Probe};

    #[test]
    fn stable_layout() {
        let mut filter = Filter::new();
        filter.insert("AbCdEf");
        let mut expected = [0_u8; 4096];
        for bit in [
            776, 784, 792, 800, 808, 816, 2422, 3099, 3776, 4453, 5842, 7830, 11007, 11717, 14894,
            19029,
        ] {
            expected[bit / 8] |= 1 << (bit % 8);
        }
        assert_eq!(filter.bytes(), expected);
    }

    #[test]
    fn short_and_empty_queries() {
        let mut filter = Filter::new();
        assert!(Probe::new("").may_match(filter.bytes()));
        assert!(!Probe::new("x").may_match(filter.bytes()));
        filter.insert("X");
        filter.insert("YZ");
        assert!(Probe::new("x").may_match(filter.bytes()));
        assert!(Probe::new("yz").may_match(filter.bytes()));
        assert!(!Probe::new("w").may_match(filter.bytes()));
        assert!(!Probe::new("xy").may_match(filter.bytes()));
    }

    #[test]
    fn runs_are_case_insensitive_and_do_not_cross_names() {
        let mut filter = Filter::new();
        filter.insert("x-aAaA");
        filter.insert("AaA-y");
        assert!(Probe::new("AAAA").may_match(filter.bytes()));
        assert!(!Probe::new("aaaaa").may_match(filter.bytes()));
        filter.insert("AaaaaaaaaAA");
        assert!(Probe::new("aaaaaaaaaaa").may_match(filter.bytes()));
    }

    #[test]
    fn six_byte_window_separates_names_sharing_all_short_windows() {
        let mut filter = Filter::new();
        filter.insert("Message-0123450.txt");
        filter.insert("Message-0023456.txt");
        let probe = Probe::new("message-0123456.txt");
        assert!(!probe.may_match(filter.bytes()));
        filter.insert("Message-0123456.txt");
        assert!(probe.may_match(filter.bytes()));
    }

    #[test]
    fn preserves_substrings_of_whole_string_lowercase() {
        for name in [
            "",
            "Message-0999999.TXT",
            "\u{212a}elvin-\u{130}.txt",
            "\u{39f}\u{3a3}-\u{39f}\u{3a3}A",
            "a\u{00c9}\u{6587}\u{4ef6}\u{1f680}42",
            "aaaaaaaabaaaaaaa",
        ] {
            let mut filter = Filter::new();
            filter.insert(name);
            let lower = name.to_lowercase();
            for value in [name, lower.as_str()] {
                for (start, _) in value.char_indices() {
                    for end in start..=value.len() {
                        if let Some(query) = value.get(start..end)
                            && lower.contains(&query.to_lowercase())
                        {
                            assert!(
                                Probe::new(query).may_match(filter.bytes()),
                                "{name:?} {query:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn long_interior_match_survives_sampling() {
        let query = "A\u{130}\u{6587}b".repeat(4096);
        let mut filter = Filter::new();
        filter.insert(&format!("prefix-{query}-suffix"));
        assert!(Probe::new(&query.to_lowercase()).may_match(filter.bytes()));
        assert!(!Probe::new(&query).may_match(&[0; FILTER_BYTES]));
    }

    #[test]
    #[ignore = "million-name selectivity benchmark"]
    fn tail_candidates() {
        const FILES: usize = 1_000_000;
        const BLOCK: usize = 512;
        let queries = [
            "message-0999999.txt",
            "0999999",
            "999999",
            "99999",
            "message-1000000.txt",
        ];
        let probes = queries.map(Probe::new);
        let mut counts = [0; 5];
        for start in (0..FILES).step_by(BLOCK) {
            let mut filter = Filter::new();
            for i in start..(start + BLOCK).min(FILES) {
                filter.insert(&format!("Message-{i:07}.txt"));
            }
            for (probe, count) in probes.iter().zip(&mut counts) {
                *count += usize::from(probe.may_match(filter.bytes()));
            }
            if start + BLOCK >= FILES {
                assert!(probes[0].may_match(filter.bytes()));
            }
        }
        for (query, count) in queries.into_iter().zip(counts) {
            eprintln!("{query}: {count} of {} blocks", FILES.div_ceil(BLOCK));
        }
        assert_eq!(counts, [1, 1, 1, 10, 0]);
    }
}
