//! Compile-time checks of the auto-trait contract.

use rclipboard::{Clipboard, Error, Image, Options};

const fn assert_send_sync_static<T: Send + Sync + 'static>() {}

const _: () = {
    assert_send_sync_static::<Clipboard>();
    assert_send_sync_static::<Options>();
    assert_send_sync_static::<Error>();
    assert_send_sync_static::<Image>();
};
