// Copyright (c) The nextest Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Parsers for the Linux `/proc` files read by the Linux signals.

/// Parses the aggregate `cpu` line of `/proc/stat` into `(idle, iowait,
/// total)` jiffies.
///
/// Total is the sum of the first eight fields (`user` through `steal`) except
/// `iowait`, which is reported apart because it can decrease. The `guest`
/// fields are already included in `user` and `nice`.
pub(super) fn parse_proc_stat(text: &str) -> Option<(u64, u64, u64)> {
    let line = text.lines().find(|line| {
        line.split_ascii_whitespace()
            .next()
            .is_some_and(|first| first == "cpu")
    })?;
    let fields: Vec<u64> = line
        .split_ascii_whitespace()
        .skip(1)
        .take(8)
        .map(|field| field.parse().ok())
        .collect::<Option<_>>()?;
    // Kernels since 2.6.11 report at least eight fields.
    if fields.len() < 8 {
        return None;
    }
    let (idle, iowait) = (fields[3], fields[4]);
    let total = fields.iter().sum::<u64>() - iowait;
    Some((idle, iowait, total))
}

/// Counts the per-CPU `cpuN` lines of `/proc/stat`: the CPUs online on the
/// host.
pub(super) fn count_cpus(text: &str) -> usize {
    text.lines()
        .filter(|line| {
            // The aggregate `cpu` line has whitespace right after the prefix,
            // so its id is empty.
            line.strip_prefix("cpu")
                .and_then(|rest| rest.split(|c: char| c.is_ascii_whitespace()).next())
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        })
        .count()
}

/// The cumulative stall times of a `/proc/pressure/*` file, in microseconds.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct PsiTotals {
    pub(super) some_us: Option<u64>,
    pub(super) full_us: Option<u64>,
}

/// Parses a PSI file such as `/proc/pressure/memory`:
///
/// ```text
/// some avg10=0.00 avg60=0.00 avg300=0.00 total=12345
/// full avg10=0.00 avg60=0.00 avg300=0.00 total=6789
/// ```
pub(super) fn parse_psi(text: &str) -> PsiTotals {
    let mut totals = PsiTotals::default();
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let kind = fields.next();
        let total = fields
            .find_map(|field| field.strip_prefix("total="))
            .and_then(|total| total.parse().ok());
        match kind {
            Some("some") => totals.some_us = total,
            Some("full") => totals.full_us = total,
            _ => {}
        }
    }
    totals
}

/// Finds the value of `key` in a `/proc/vmstat`-style file of `key value`
/// lines.
pub(super) fn parse_vmstat(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        (name == key).then(|| value.trim().parse().ok()).flatten()
    })
}

/// Parses a `/proc/<pid>/task/<tid>/schedstat` file into the thread's time on
/// a CPU and its time waiting on a run queue, in nanoseconds:
///
/// ```text
/// 27297577 1050 5
/// ```
///
/// The third field, the number of times the thread ran, is not needed.
pub(super) fn parse_schedstat(text: &str) -> Option<(u64, u64)> {
    let mut fields = text
        .split_ascii_whitespace()
        .map(|field| field.parse().ok());
    Some((fields.next()??, fields.next()??))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat() {
        let cases = [
            (
                // The total is 100 + 5 + 50 + 1000 + 3 + 2 + 1, without the
                // iowait of 20 and the guest fields.
                "the aggregate line",
                "cpu  100 5 50 1000 20 3 2 1 7 0\n\
                 cpu0 50 2 25 500 10 1 1 0 3 0\n\
                 intr 12345\n",
                Some((1000, 20, 1161)),
            ),
            ("empty", "", None),
            ("no aggregate line", "cpu0 1 2 3 4 5 6 7 8\n", None),
            ("too few fields", "cpu 1 2 3 4\n", None),
            ("not a number", "cpu 1 2 x 4 5 6 7 8\n", None),
        ];
        for (case, text, expected) in cases {
            assert_eq!(parse_proc_stat(text), expected, "{case}");
        }
    }

    #[test]
    fn proc_stat_cpu_count() {
        let cases = [
            (
                "per-CPU lines, but not the aggregate line or cpufreq",
                "cpu  1 2 3 4 5 6 7 8\ncpu0 1 2 3 4 5 6 7 8\ncpu1 1 2 3 4 5 6 7 8\n\
                 cpu12 1 2 3 4 5 6 7 8\ncpufreq 3\nintr 1\n",
                3,
            ),
            ("empty", "", 0),
        ];
        for (case, text, expected) in cases {
            assert_eq!(count_cpus(text), expected, "{case}");
        }
    }

    #[test]
    fn psi_files() {
        let cases = [
            (
                "memory",
                "some avg10=0.12 avg60=0.05 avg300=0.01 total=123456\n\
                 full avg10=0.00 avg60=0.00 avg300=0.00 total=789\n",
                PsiTotals {
                    some_us: Some(123456),
                    full_us: Some(789),
                },
            ),
            (
                "without a full line",
                "some avg10=1.00 avg60=0.50 avg300=0.10 total=42\n",
                PsiTotals {
                    some_us: Some(42),
                    full_us: None,
                },
            ),
            ("garbage", "garbage", PsiTotals::default()),
        ];
        for (case, text, expected) in cases {
            assert_eq!(parse_psi(text), expected, "{case}");
        }
    }

    #[test]
    fn schedstat_files() {
        let cases = [
            ("a thread", "27297577 1050 5\n", Some((27297577, 1050))),
            ("without CONFIG_SCHED_INFO", "0 0 0\n", Some((0, 0))),
            ("too few fields", "27297577\n", None),
            ("not a number", "x 1050 5\n", None),
            ("empty", "", None),
        ];
        for (case, text, expected) in cases {
            assert_eq!(parse_schedstat(text), expected, "{case}");
        }
    }

    #[test]
    fn vmstat_lookup() {
        let text = "nr_free_pages 1234\npswpin 99\npswpout 7\n";
        let cases = [
            ("an exact key", "pswpin", Some(99)),
            ("a prefix of a key", "pswp", None),
            ("a missing key", "missing", None),
        ];
        for (case, key, expected) in cases {
            assert_eq!(parse_vmstat(text, key), expected, "{case}");
        }
    }
}
