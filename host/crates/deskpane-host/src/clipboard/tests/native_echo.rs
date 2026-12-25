use super::*;

#[test]
fn only_a_confirmed_owner_filtered_write_can_yield_to_a_later_picture() {
    for (owned, result, news) in [
        (true, Ok(()), true),
        (false, Ok(()), false),
        (true, Err(WriteFailure::Uncertain("partial".into())), false),
        (true, Err(WriteFailure::Uncertain("timeout".into())), false),
    ] {
        let mut clip = ClipboardCoordinator::default();
        let mut ack = begin(&mut clip, "remote", "X");
        let success = result.is_ok();
        clip.finish_write(&mut ack, "X".into(), result);
        if owned && success {
            clip.owner_filtered(&ack);
        }
        assert!(!clip.is_news("X"));
        clip.forget_last();
        assert_eq!(clip.next_seq(), 2);
        assert_eq!(clip.is_news("X"), news);
        let update = clip.handle_local_change("host", "X".into(), true);
        assert_eq!(update.and_then(|u| u.host_seq), news.then_some(3));
        if news {
            assert!(clip.handle_local_change("host", "X".into(), true).is_none());
        }
    }
}

#[test]
fn a_stale_success_cannot_retire_an_uncertain_write() {
    let mut clip = ClipboardCoordinator::default();
    let mut old = begin(&mut clip, "first", "X");
    clip.finish_write(&mut old, "X".into(), Ok(()));
    let mut new = begin(&mut clip, "second", "X");
    clip.finish_write(&mut new, "X".into(), Err(WriteFailure::Uncertain("timeout".into())));
    clip.owner_filtered(&old);
    clip.owner_filtered(&new);
    clip.forget_last();
    assert!(!clip.is_news("X"));
    assert!(clip.handle_local_change("host", "X".into(), true).is_none());
}
