//! Privileged input on Default. Capture remains in the low-latency user agent.
use crate::{
    ctl::{CtlClient, CtlServer, Input, Msg, Reply},
    episode, token,
};
use anyhow::{anyhow, Result};
use hrafnspan_input::{HeldInput, Injector, InputCaps, InputError};
use hrafnspan_proto::InputEvent;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Supervisor {
    child: Option<(u32, u64, token::Spawned, PathBuf)>,
    retry: Option<Instant>,
}
impl Supervisor {
    pub fn maintain(&mut self, out: &Path) {
        let session = token::console_session().filter(|s| {
            token::process_in_session("hrafnspan-agent.exe", *s)
                .ok()
                .flatten()
                .is_some()
        });
        if self
            .child
            .as_ref()
            .is_some_and(|(s, _, p, _)| Some(*s) != session || p.wait(0).is_some())
        {
            self.clear();
            self.retry = Some(Instant::now());
        }
        if self.child.is_none()
            && self
                .retry
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            if let Some(session) = session {
                self.retry = Some(Instant::now());
                let dir = out.join("input");
                let nonce = episode::new_nonce();
                let spawn = (|| {
                    let handle = token::system_token(session)?;
                    let args = vec![
                        "input-helper".into(),
                        "--session".into(),
                        session.to_string(),
                        "--nonce".into(),
                        format!("{nonce:x}"),
                        "--out-dir".into(),
                        dir.display().to_string(),
                    ];
                    let result = token::spawn_on_desktop(
                        handle,
                        &std::env::current_exe()?,
                        &args,
                        "winsta0\\Default",
                    );
                    unsafe {
                        let _ = windows::Win32::Foundation::CloseHandle(handle);
                    }
                    result
                })();
                match spawn {
                    Ok(child) => self.child = Some((session, nonce, child, dir)),
                    Err(error) => crate::log_line(
                        &out.join("elevate.jsonl"),
                        serde_json::json!({"event":"desktop_input_spawn_failed","error":error.to_string()}),
                    ),
                }
            }
        }
        if let Some((session, nonce, child, dir)) = &self.child {
            let _ = episode::write(
                dir,
                &episode::EpisodeInfo {
                    session: *session,
                    nonce: *nonce,
                    pid: child.pid,
                    secure: false,
                    started_at: crate::svc::iso_utc(),
                },
            );
        }
    }
    fn clear(&mut self) {
        if let Some((_, _, child, dir)) = self.child.take() {
            let _ = child.kill();
            episode::clear(&dir);
        }
    }
}
impl Drop for Supervisor {
    fn drop(&mut self) {
        self.clear();
    }
}

fn to_event(input: &Input) -> Option<InputEvent> {
    Some(match input {
        Input::KeyScan {
            vk,
            scan,
            extended,
            down,
        } => {
            if *down {
                InputEvent::KeyDown {
                    vk: *vk,
                    scan: *scan,
                    extended: *extended,
                }
            } else {
                InputEvent::KeyUp {
                    vk: *vk,
                    scan: *scan,
                    extended: *extended,
                }
            }
        }
        Input::MoveAbs { x, y } => InputEvent::MouseMove { x: *x, y: *y },
        Input::MoveRel { dx, dy } => InputEvent::MouseMoveRelative { dx: *dx, dy: *dy },
        Input::Button { button, down } => {
            if *down {
                InputEvent::MouseButtonDown {
                    button: *button,
                    x: i32::MIN,
                    y: i32::MIN,
                }
            } else {
                InputEvent::MouseButtonUp {
                    button: *button,
                    x: i32::MIN,
                    y: i32::MIN,
                }
            }
        }
        Input::Wheel { delta } => InputEvent::Wheel {
            delta: (*delta).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
            x: i32::MIN,
            y: i32::MIN,
        },
        Input::Key { vk, down } => {
            if *down {
                InputEvent::KeyDown {
                    vk: *vk,
                    scan: 0,
                    extended: false,
                }
            } else {
                InputEvent::KeyUp {
                    vk: *vk,
                    scan: 0,
                    extended: false,
                }
            }
        }
        Input::Text(_) => return None,
    })
}
fn items(ev: &InputEvent) -> Option<Vec<Input>> {
    Some(match ev {
        InputEvent::MouseMove { x, y } => vec![Input::MoveAbs { x: *x, y: *y }],
        InputEvent::MouseMoveRelative { dx, dy } => vec![Input::MoveRel { dx: *dx, dy: *dy }],
        InputEvent::MouseButtonDown { button, x, y } => vec![
            Input::MoveAbs { x: *x, y: *y },
            Input::Button {
                button: *button,
                down: true,
            },
        ],
        InputEvent::MouseButtonUp { button, x, y } => vec![
            Input::MoveAbs { x: *x, y: *y },
            Input::Button {
                button: *button,
                down: false,
            },
        ],
        InputEvent::Wheel { delta, x, y } => vec![
            Input::MoveAbs { x: *x, y: *y },
            Input::Wheel {
                delta: i32::from(*delta),
            },
        ],
        InputEvent::KeyDown { vk, scan, extended } => vec![Input::KeyScan {
            vk: *vk,
            scan: *scan,
            extended: *extended,
            down: true,
        }],
        InputEvent::KeyUp { vk, scan, extended } => vec![Input::KeyScan {
            vk: *vk,
            scan: *scan,
            extended: *extended,
            down: false,
        }],
        _ => return None,
    })
}

pub fn run(session: u32, nonce: u64, out: &Path) -> Result<()> {
    let sid = token::session_user_sid(session).ok_or_else(|| anyhow!("no interactive user"))?;
    let server = CtlServer::create(session, nonce, move |pid, _| {
        token::session_of(pid) == Some(session)
            && token::process_user_sid(pid).is_some_and(|actual| actual.eq_ignore_ascii_case(&sid))
    })?;
    let mut injector = hrafnspan_input::create()?;
    let log = out.join("input.jsonl");
    crate::log_line(
        &log,
        serde_json::json!({"event":"desktop_input_ready","session":session}),
    );
    loop {
        let Some(conn) = server.accept_with_timeout(Duration::from_millis(100)) else {
            continue;
        };
        conn.send(&Reply::HelloAck {
            session,
            nonce,
            width: 0,
            height: 0,
            secure: false,
        })?;
        let mut held = HeldInput::new();
        loop {
            match conn.recv(Duration::from_millis(100)) {
                Ok(Some(Msg::Input { seq, items })) => {
                    let result: Result<()> = (|| {
                        for item in &items {
                            if let Input::Text(text) = item {
                                injector.inject_text(text)?;
                            } else if let Some(mut ev) = to_event(item) {
                                // Button/wheel coordinates use the already positioned cursor.
                                if matches!(
                                    ev,
                                    InputEvent::MouseButtonDown { .. }
                                        | InputEvent::MouseButtonUp { .. }
                                        | InputEvent::Wheel { .. }
                                ) {
                                    let mut point = windows::Win32::Foundation::POINT::default();
                                    unsafe {
                                        windows::Win32::UI::WindowsAndMessaging::GetCursorPos(
                                            &mut point,
                                        )?;
                                    }
                                    match &mut ev {
                                        InputEvent::MouseButtonDown { x, y, .. }
                                        | InputEvent::MouseButtonUp { x, y, .. }
                                        | InputEvent::Wheel { x, y, .. } => {
                                            *x = point.x;
                                            *y = point.y;
                                        }
                                        _ => {}
                                    }
                                }
                                injector.inject(&ev)?;
                                held.observe(&ev);
                            }
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        crate::log_line(
                            &log,
                            serde_json::json!({"event":"desktop_input_failed","error":error.to_string()}),
                        );
                        let _ = conn.send(&Reply::Bye {});
                        break;
                    }
                    if conn.send(&Reply::Ack { seq }).is_err() {
                        break;
                    }
                }
                Ok(Some(Msg::Bye {} | Msg::Stop {})) | Err(_) => break,
                _ => {}
            }
        }
        for ev in held.release_events() {
            let _ = injector.inject(&ev);
        }
    }
}

fn elevated_foreground() -> bool {
    use windows::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY},
        System::Threading::{OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
        UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
    };
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut handle = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut handle);
        let _ = CloseHandle(process);
        if opened.is_err() {
            return false;
        }
        let mut value = TOKEN_ELEVATION::default();
        let mut size = 0;
        let result = GetTokenInformation(
            handle,
            TokenElevation,
            Some((&mut value as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        let _ = CloseHandle(handle);
        result.is_ok() && value.TokenIsElevated != 0
    }
}
struct PrivilegedInjector {
    inner: Box<dyn Injector>,
    client: Option<(u64, CtlClient)>,
    seq: u32,
    session: u32,
}
pub fn wrap(inner: Box<dyn Injector>) -> Box<dyn Injector> {
    if hrafnspan_vdd::provision::is_elevated() {
        return inner;
    }
    Box::new(PrivilegedInjector {
        inner,
        client: None,
        seq: 0,
        session: token::session_of(std::process::id()).unwrap_or(0),
    })
}
impl PrivilegedInjector {
    fn send(&mut self, items: Vec<Input>) -> Result<()> {
        let info = episode::current(&crate::default_out_dir().join("input"), self.session)
            .ok_or_else(|| anyhow!("privileged input service unavailable"))?;
        if self
            .client
            .as_ref()
            .is_none_or(|(nonce, _)| *nonce != info.nonce)
        {
            let client = CtlClient::connect(self.session, info.nonce, Duration::from_millis(50))?;
            if !matches!(client.handshake(&std::env::current_exe()?.display().to_string(),Duration::from_millis(250))?,Reply::HelloAck{session,nonce,secure:false,..} if session==self.session && nonce==info.nonce)
            {
                return Err(anyhow!("privileged input handshake mismatch"));
            }
            self.client = Some((info.nonce, client));
        }
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        let result = (|| {
            let client = &self.client.as_ref().unwrap().1;
            client.send(&Msg::Input { seq, items })?;
            match client.recv(Duration::from_millis(250))? {
                Some(Reply::Ack { seq: actual }) if actual == seq => Ok(()),
                _ => Err(anyhow!("privileged input not acknowledged")),
            }
        })();
        if result.is_err() {
            self.client = None;
        }
        result
    }
}
impl Injector for PrivilegedInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        if elevated_foreground() {
            if let Some(batch) = items(event) {
                return self
                    .send(batch)
                    .map_err(|e| InputError::Platform(e.to_string()));
            }
        }
        match self.inner.inject(event) {
            Ok(()) => Ok(()),
            Err(error) => {
                if let Some(batch) = items(event) {
                    self.send(batch).map_err(|_| error)
                } else {
                    Err(error)
                }
            }
        }
    }
    fn inject_text(&mut self, text: &str) -> Result<(), InputError> {
        if elevated_foreground() {
            return self
                .send(vec![Input::Text(text.into())])
                .map_err(|e| InputError::Platform(e.to_string()));
        }
        self.inner.inject_text(text)
    }
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn caps(&self) -> InputCaps {
        self.inner.caps()
    }
}
impl Drop for PrivilegedInjector {
    fn drop(&mut self) {
        if let Some((_, client)) = &self.client {
            let _ = client.send(&Msg::Bye {});
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keyboard_flags_survive_privileged_hop() {
        let event = InputEvent::KeyDown {
            vk: 0xA3,
            scan: 0x1d,
            extended: true,
        };
        let batch = items(&event).unwrap();
        assert_eq!(to_event(&batch[0]), Some(event));
    }
    #[test]
    fn click_positions_before_press() {
        let batch = items(&InputEvent::MouseButtonDown {
            button: 0,
            x: -100,
            y: 250,
        })
        .unwrap();
        assert_eq!(
            batch,
            vec![
                Input::MoveAbs { x: -100, y: 250 },
                Input::Button {
                    button: 0,
                    down: true
                }
            ]
        );
    }
}
