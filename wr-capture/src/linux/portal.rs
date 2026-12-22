// SPDX-License-Identifier: GPL-3.0-or-later

//! The desktop portal's screen-share dialog. The choice is remembered in a
//! token file, so the dialog only shows up the first time.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use dbus::arg::{PropMap, RefArg, Variant, prop_cast};
use dbus::blocking::Connection;
use dbus::blocking::stdintf::org_freedesktop_dbus::Properties;
use dbus::channel::Channel;
use dbus::message::MatchRule;

use crate::session::Failure;

/// The exit code the app takes as "the user said no".
const DENIED: i32 = 60;
const CALL: Duration = Duration::from_secs(10);
const MONITOR_OR_WINDOW: u32 = 1 | 2;
const VIRTUAL: u32 = 4;
const CURSOR_HIDDEN: u32 = 1;
const CURSOR_EMBEDDED: u32 = 2;
const PERSIST_UNTIL_REVOKED: u32 = 2;

const DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const SCREEN_CAST: &str = "org.freedesktop.portal.ScreenCast";

pub struct ScreenShare {
    /// The share lasts as long as this connection.
    _connection: Connection,
    pub remote: OwnedFd,
    pub node: u32,
}

pub fn open(token_file: Option<&Path>, cursor: bool) -> Result<ScreenShare, Failure> {
    let connection = Channel::get_private(dbus::channel::BusType::Session)
        .map(Connection::from)
        .map_err(|error| format!("cannot reach the session bus: {error}"))?;
    let portal = connection.with_proxy(DESTINATION, PATH, CALL);
    let property = |name: &str| portal.get::<u32>(SCREEN_CAST, name).unwrap_or(0);

    let session_token = Variant(Box::new("wr_capture".to_string()) as Box<dyn RefArg>);
    let options = PropMap::from([("session_handle_token".to_string(), session_token)]);
    let created = request(
        &connection,
        "CreateSession",
        |method, options| portal.method_call(SCREEN_CAST, method, (options,)),
        options,
    )?;
    let session = prop_cast::<String>(&created, "session_handle")
        .ok_or_else(|| "the portal opened no session".to_string())?
        .clone();
    let session = dbus::Path::new(session)
        .map_err(|error| format!("the portal's session is invalid: {error}"))?;

    let wanted_cursor = if cursor {
        CURSOR_EMBEDDED
    } else {
        CURSOR_HIDDEN
    };
    let saved = token_file.and_then(|path| std::fs::read_to_string(path).ok());
    let saved = saved
        .map(|token| token.trim().to_string())
        .unwrap_or_default();
    let select = |restore: &str| {
        let mut options = PropMap::new();
        let mut set = |name: &str, value: Box<dyn RefArg>| {
            options.insert(name.to_string(), Variant(value));
        };
        let sources = property("AvailableSourceTypes") & (MONITOR_OR_WINDOW | VIRTUAL);
        set("types", Box::new(sources.max(1)));
        set("multiple", Box::new(false));
        if property("AvailableCursorModes") & wanted_cursor != 0 {
            set("cursor_mode", Box::new(wanted_cursor));
        }
        set("persist_mode", Box::new(PERSIST_UNTIL_REVOKED));
        if !restore.is_empty() {
            set("restore_token", Box::new(restore.to_string()));
        }
        request(
            &connection,
            "SelectSources",
            |method, options| portal.method_call(SCREEN_CAST, method, (session.clone(), options)),
            options,
        )
    };
    if select(&saved).is_err() {
        // A token the portal no longer knows: ask the user again.
        select("")?;
    }
    let started = request(
        &connection,
        "Start",
        |method, options| portal.method_call(SCREEN_CAST, method, (session.clone(), "", options)),
        PropMap::new(),
    )?;

    if let (Some(path), Some(token)) = (token_file, prop_cast::<String>(&started, "restore_token"))
        && *token != saved
    {
        // Renamed into place: the app reads this file at any time.
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, token)
            .and_then(|()| std::fs::rename(&temp, path))
            .unwrap_or_else(|error| eprintln!("cannot save the screen choice: {error}"));
    }
    // streams: a(ua{sv}), of which only the first node id matters.
    let node = started
        .get("streams")
        .and_then(|streams| {
            let stream = streams.0.as_iter()?.next()?;
            stream.as_iter()?.next()?.as_u64()
        })
        .ok_or_else(|| "the portal shared no screen".to_string())?;
    let (remote,): (File,) = portal
        .method_call(
            SCREEN_CAST,
            "OpenPipeWireRemote",
            (session.clone(), PropMap::new()),
        )
        .map_err(|error| format!("cannot open the shared screen: {error}"))?;
    Ok(ScreenShare {
        _connection: connection,
        remote: remote.into(),
        node: node as u32,
    })
}

/// Make a portal request and wait for its response, however long the user
/// takes to answer the dialog.
fn request(
    connection: &Connection,
    method: &str,
    call: impl FnOnce(&str, PropMap) -> Result<(dbus::Path<'static>,), dbus::Error>,
    mut options: PropMap,
) -> Result<PropMap, Failure> {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let token = format!("wr_capture{}", COUNT.fetch_add(1, Ordering::Relaxed));
    let sender = connection.unique_name()[1..].replace('.', "_");
    let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
    options.insert("handle_token".into(), Variant(Box::new(token)));

    // Listen before asking: the answer can come before the call returns.
    let (answer, answered) = std::sync::mpsc::channel();
    let rule = MatchRule::new_signal("org.freedesktop.portal.Request", "Response").with_path(path);
    let listener = connection
        .add_match(rule, move |response: (u32, PropMap), _, _| {
            let _ = answer.send(response);
            true
        })
        .map_err(|error| format!("cannot listen to the portal: {error}"))?;
    call(method, options).map_err(|error| format!("screen share {method}: {error}"))?;
    let (code, results) = loop {
        if let Ok(response) = answered.try_recv() {
            break response;
        }
        connection
            .process(Duration::from_secs(1))
            .map_err(|error| format!("the portal went away: {error}"))?;
    };
    let _ = connection.remove_match(listener);
    match code {
        0 => Ok(results),
        1 => Err(Failure {
            code: DENIED,
            message: "the screen share was denied".into(),
        }),
        _ => Err(format!("the portal could not share the screen ({method})")
            .to_string()
            .into()),
    }
}
