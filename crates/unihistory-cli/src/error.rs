use anyhow::Error;

// Formats an error chain while dropping redundant trailing causes (such as rusqlite's repeated message after its error code).
pub(crate) fn format_error(error: &Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    for cause in error.chain() {
        let message = cause.to_string();
        if parts.last().is_some_and(|prev| {
            *prev == message
                || (!prev.is_empty()
                    && message
                        .strip_suffix(prev.as_str())
                        .is_some_and(|prefix| prefix.ends_with(": ")))
        }) {
            continue;
        }
        parts.push(message);
    }
    parts.join(": ")
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use anyhow::{Error, anyhow};

    #[derive(Debug)]
    struct Wrapped {
        outer: &'static str,
        inner: Box<dyn std::error::Error + Send + Sync>,
    }

    impl fmt::Display for Wrapped {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.outer)
        }
    }

    impl std::error::Error for Wrapped {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(self.inner.as_ref())
        }
    }

    #[derive(Debug)]
    struct Leaf(&'static str);

    impl fmt::Display for Leaf {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Leaf {}

    #[test]
    fn collapses_redundant_suffix_and_keeps_distinct_context() {
        let sqlite = Error::new(Wrapped {
            outer: "file is not a database",
            inner: Box::new(Leaf("Error code 26: file is not a database")),
        });
        assert_eq!(
            super::format_error(&sqlite),
            "file is not a database",
            "redundant sqlite error code suffix should collapse"
        );
        let with_context = sqlite.context("opening foo.db");
        assert_eq!(
            super::format_error(&with_context),
            "opening foo.db: file is not a database",
            "outer context should stay intact"
        );
        assert_eq!(
            super::format_error(&anyhow!("plain error")),
            "plain error",
            "single error should remain unchanged"
        );
    }
}
