use super::EncodeError;

/// Result of a single ProcessOutput call, including any type negotiation.
pub(super) enum Output<T> {
    Sample(T),
    Empty,
    FormatChanged,
}

pub(super) fn pull<T>(
    is_async: bool,
    mut process: impl FnMut() -> Result<Output<T>, EncodeError>,
) -> Result<Option<T>, EncodeError> {
    // One METransformHaveOutput permits exactly one ProcessOutput, even
    // when that call requests a new type. A synchronous MFT has no such
    // event, so pull again after negotiating, but never spin in the driver.
    for _ in 0..2 {
        match process()? {
            Output::Sample(sample) => return Ok(Some(sample)),
            Output::Empty => return Ok(None),
            Output::FormatChanged if is_async => return Ok(None),
            Output::FormatChanged => {}
        }
    }
    Err(EncodeError::Backend(
        "MFT repeated output format change".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_async_output_event_permits_one_call_even_across_a_format_change() {
        let mut calls = 0;
        let mut have_output = |event| {
            pull(true, || {
                calls += 1;
                if calls != event {
                    return Err(EncodeError::Backend("E_UNEXPECTED".into()));
                }
                Ok(match event {
                    1 => Output::FormatChanged,
                    2 => Output::Sample("first frame"),
                    _ => Output::Empty,
                })
            })
        };
        assert_eq!(have_output(1).unwrap(), None);
        assert_eq!(have_output(2).unwrap(), Some("first frame"));
        assert_eq!(have_output(3).unwrap(), None);
        assert_eq!(calls, 3);
    }

    #[test]
    fn a_sync_transform_can_deliver_the_first_frame_in_the_same_pull() {
        let mut replies = [Output::FormatChanged, Output::Sample(1)].into_iter();
        assert_eq!(
            pull(false, || Ok(replies.next().unwrap())).unwrap(),
            Some(1)
        );
        assert!(replies.next().is_none());
    }

    #[test]
    fn negotiation_errors_are_terminal_and_repeated_sync_changes_are_bounded() {
        for is_async in [false, true] {
            let mut calls = 0;
            let result = pull::<()>(is_async, || {
                calls += 1;
                assert_eq!(calls, 1);
                Err(EncodeError::Backend("SetOutputType".into()))
            });
            assert!(matches!(result, Err(EncodeError::Backend(s)) if s == "SetOutputType"));
        }
        let mut calls = 0;
        let result = pull::<()>(false, || {
            calls += 1;
            assert!(calls <= 2);
            Ok(Output::FormatChanged)
        });
        assert!(result.is_err());
    }
}
