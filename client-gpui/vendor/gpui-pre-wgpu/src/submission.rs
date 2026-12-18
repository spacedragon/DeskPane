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
    fn skipped_and_failed_submissions_do_not_inspect_the_scene() {
        let mut receipts = 0;
        for result in [None, Some(false), Some(true)] {
            super::finish(result.unwrap_or(false), || receipts += 1);
            assert_eq!(receipts, usize::from(result == Some(true)));
        }
    }
}
