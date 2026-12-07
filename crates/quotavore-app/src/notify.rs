//! System notifications posted from the app bundle, so macOS shows them as Quotavore (its
//! name, its icon, its own switch in System Settings › Notifications) and a click opens
//! the app. The agent runs `quotavore-app --notify <title> <body>`: this posts and exits
//! without starting the UI. If that fails, the agent falls back to osascript.

#[cfg(target_os = "macos")]
mod mac {
    use std::sync::mpsc;
    use std::time::Duration;

    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNNotificationSound,
        UNUserNotificationCenter,
    };

    fn describe(err: *mut NSError, fallback: &str) -> String {
        // SAFETY: the framework passes either null or a valid NSError for the block's lifetime
        unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_else(|| fallback.to_owned())
    }

    /// Ask once for permission (macOS shows its prompt the first time) and wait for the answer.
    pub fn authorize(wait: Duration) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |granted: Bool, err: *mut NSError| {
            let _ = tx.send(if granted.as_bool() {
                Ok(())
            } else {
                Err(describe(err, "notifications are off for Quotavore in System Settings › Notifications"))
            });
        });
        UNUserNotificationCenter::currentNotificationCenter()
            .requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound, &done);
        rx.recv_timeout(wait).map_err(|_| "no answer from the notification service".to_owned())?
    }

    pub fn post(title: &str, body: &str) -> Result<(), String> {
        authorize(Duration::from_secs(30))?;
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        let id = format!("quotavore-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0));
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str(&id), &content, None);
        let (tx, rx) = mpsc::channel();
        let done = RcBlock::new(move |err: *mut NSError| {
            let _ = tx.send(if err.is_null() { Ok(()) } else { Err(describe(err, "couldn't post the notification")) });
        });
        UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&request, Some(&done));
        rx.recv_timeout(Duration::from_secs(10)).map_err(|_| "no answer from the notification service".to_owned())?
    }
}

#[cfg(target_os = "macos")]
pub use mac::{authorize, post};

#[cfg(not(target_os = "macos"))]
pub fn post(_title: &str, _body: &str) -> Result<(), String> {
    Err("not supported on this platform".into())
}

/// `quotavore-app --notify <title> <body>`: post and return the exit code, or None when the
/// arguments aren't a notify request (start the app as usual).
pub fn from_args() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("--notify") {
        return None;
    }
    let title = args.get(1).map(String::as_str).unwrap_or("Quotavore");
    let body = args.get(2).map(String::as_str).unwrap_or("");
    Some(match post(title, body) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("quotavore-app: {e}");
            1
        }
    })
}
