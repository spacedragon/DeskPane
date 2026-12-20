// The device error callback may run later. A missing submission index is
// already a failure and must prevent both presentation and the receipt.
pub(crate) fn require_index<T>(index: Option<T>) -> std::io::Result<()> {
    index
        .map(drop)
        .ok_or_else(|| std::io::Error::other("GPU frame submission did not start"))
}

// DeskPane: an acquired texture alone is insufficient for a receipt.
pub(crate) fn finish(submitted: bool, inspect_scene: impl FnOnce()) -> bool {
    if submitted {
        inspect_scene();
    }
    submitted
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_submission_index_fails_before_any_error_callback() {
        let mut receipts = 0;
        let result = super::require_index(None::<u64>);
        assert!(result.is_err());
        assert!(!super::finish(result.is_ok(), || receipts += 1));
        assert_eq!(receipts, 0);
        assert!(super::require_index(Some(1)).is_ok());
    }

    #[test]
    fn skipped_and_failed_submissions_do_not_inspect_the_scene() {
        let mut receipts = 0;
        for result in [None, Some(false), Some(true)] {
            super::finish(result.unwrap_or(false), || receipts += 1);
            assert_eq!(receipts, usize::from(result == Some(true)));
        }
    }
}
