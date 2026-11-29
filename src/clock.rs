use std::mem::MaybeUninit;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn timestamp() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => format!("{}.{:03}", d.as_secs(), d.subsec_millis()),
        Err(_) => "TIME_ERROR".to_string(),
    }
}

pub(crate) fn local_clock() -> (String, String) {
    unsafe {
        let raw = libc::time(std::ptr::null_mut());
        if raw == -1 {
            return ("TZ?".to_string(), "TIME_ERROR".to_string());
        }
        let mut local = MaybeUninit::<libc::tm>::uninit();
        if libc::localtime_r(&raw, local.as_mut_ptr()).is_null() {
            return ("TZ?".to_string(), "TIME_ERROR".to_string());
        }
        let local = local.assume_init();
        let mut zone = [0u8; 64];
        let count = libc::strftime(
            zone.as_mut_ptr().cast(), zone.len(), b"%Z\0".as_ptr().cast(), &local,
        );
        let zone = if count == 0 {
            "TZ?".to_string()
        } else {
            String::from_utf8_lossy(&zone[..count]).into_owned()
        };
        (zone, format!(
            "{:02}:{:02}:{:02}",
            local.tm_hour, local.tm_min, local.tm_sec
        ))
    }
}
