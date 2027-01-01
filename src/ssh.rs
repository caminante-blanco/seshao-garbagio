use crate::{SiteHandle, render_ansi_route};
use russh::server::{
    Auth, ChannelOpenHandle, Config as SshConfig, Handler, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelId, Pty};
use seshao_garbagio::config::Config;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

const MAX_CHANNELS_PER_CLIENT: usize = 4;
const MAX_INPUT_BUF_LEN: usize = 256;
pub(crate) const MAX_CMDS_PER_CHUNK: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EscState {
    None,
    Start,
    Csi,
    Osc { saw_esc: bool },
}

struct AnsiSessionState {
    current: String,
    history: Vec<String>,
    links: Vec<(usize, String, bool)>,
    input_buf: String,
    last_was_cr: bool,
    esc: EscState,
}

impl AnsiSessionState {
    fn new() -> Self {
        Self {
            current: "/".to_string(),
            history: Vec::new(),
            links: Vec::new(),
            input_buf: String::new(),
            last_was_cr: false,
            esc: EscState::None,
        }
    }
}

pub struct SeshaoSshHandler {
    cfg: Arc<Config>,
    site: SiteHandle,
    base_url: String,
    sessions: HashMap<ChannelId, AnsiSessionState>,
    peer_ip: String,
}

impl SeshaoSshHandler {
    fn render_current(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
        status_msg: Option<&str>,
    ) -> Result<(), russh::Error> {
        let Some(state) = self.sessions.get_mut(&channel) else {
            return Ok(());
        };
        let (out, links, page_bg, page_fg) =
            render_ansi_route(&self.cfg, &self.site, &state.current, &self.base_url);
        let max_n = links.len();
        state.links = links;

        let osc = seshao_garbagio::render::ansi::page_osc_colors(page_bg, page_fg);
        let fg = seshao_garbagio::render::ansi::page_base_fg(page_fg);
        let mut frame = format!("{osc}\x1b[0m\x1b[2J\x1b[H");
        frame.push_str(&out);
        if let Some(msg) = status_msg {
            frame.push_str(&format!("\r\n{fg}\x1b[1m{msg}\x1b[0m{fg}\r\n"));
        }
        frame.push_str(&format!(
            "\r\n{fg}[{}]  1-{max_n}: link  |  b: back  |  r: reload  |  /path: go  |  q: quit\x1b[0m{fg}\r\n> ",
            state.current
        ));
        session.data(channel, frame.into_bytes())?;
        Ok(())
    }

    fn handle_command(
        &mut self,
        channel: ChannelId,
        cmd: &str,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let cmd = cmd.trim();
        let mut status: Option<String> = None;

        if cmd.eq_ignore_ascii_case("q") || cmd.eq_ignore_ascii_case("quit") {
            let bye = format!(
                "{}Bye.\r\n",
                seshao_garbagio::render::ansi::reset_osc_colors()
            );
            session.data(channel, bye.into_bytes())?;
            let _ = session.eof(channel);
            let _ = session.exit_status_request(channel, 0);
            session.close(channel)?;
            self.sessions.remove(&channel);
            return Ok(());
        }

        if let Some(state) = self.sessions.get_mut(&channel) {
            if cmd.eq_ignore_ascii_case("b") || cmd.eq_ignore_ascii_case("back") {
                if let Some(prev) = state.history.pop() {
                    state.current = prev;
                } else {
                    status = Some("Already at the start of history.".to_string());
                }
            } else if cmd.eq_ignore_ascii_case("r")
                || cmd.eq_ignore_ascii_case("reload")
                || cmd.is_empty()
            {
                // re-render
            } else if cmd.starts_with('/') {
                if cmd != state.current {
                    let prev = std::mem::replace(&mut state.current, cmd.to_string());
                    if state.history.len() >= 64 {
                        state.history.remove(0);
                    }
                    state.history.push(prev);
                }
            } else if let Ok(idx) = cmd.parse::<usize>() {
                if let Some((_, target, is_internal)) =
                    state.links.iter().find(|(num, _, _)| *num == idx)
                {
                    if *is_internal {
                        let target = target.clone();
                        if target != state.current {
                            let prev = std::mem::replace(&mut state.current, target);
                            if state.history.len() >= 64 {
                                state.history.remove(0);
                            }
                            state.history.push(prev);
                        }
                    } else {
                        status = Some(format!("External link (not fetched): {target}"));
                    }
                } else {
                    status = Some(format!("No link [{idx}] on this page."));
                }
            } else {
                status = Some(format!("Unknown command: {cmd}"));
            }
        }

        self.render_current(channel, session, status.as_deref())
    }
}

impl Handler for SeshaoSshHandler {
    type Error = russh::Error;

    // Anonymous read-only browsing (no account required).
    async fn auth_none(&mut self, user: &str) -> Result<Auth, Self::Error> {
        crate::log_access(format!(
            "proto=ssh ip={} event=auth_none user=\"{}\"",
            self.peer_ip,
            crate::sanitize_log(user, crate::MAX_LOG_LEN)
        ));
        Ok(Auth::Accept)
    }

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        crate::log_access(format!(
            "proto=ssh ip={} event=auth_password user=\"{}\" pass=\"{}\"",
            self.peer_ip,
            crate::sanitize_log(user, crate::MAX_LOG_LEN / 2),
            crate::sanitize_log(password, crate::MAX_LOG_LEN / 2)
        ));
        Ok(Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        crate::log_access(format!(
            "proto=ssh ip={} event=auth_publickey user=\"{}\" alg=\"{}\" fp=\"{}\"",
            self.peer_ip,
            crate::sanitize_log(user, crate::MAX_LOG_LEN / 2),
            crate::sanitize_log(key.algorithm.as_str(), crate::MAX_LOG_LEN / 2),
            key.public_key.fingerprint(russh::keys::HashAlg::Sha256)
        ));
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<russh::server::Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if self.sessions.len() >= MAX_CHANNELS_PER_CLIENT {
            return Err(russh::Error::Disconnect);
        }
        self.sessions.insert(channel.id(), AnsiSessionState::new());
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        crate::log_access(format!(
            "proto=ssh ip={} event=pty term=\"{}\" size={}x{}",
            self.peer_ip,
            crate::sanitize_log(term, crate::MAX_LOG_LEN),
            col_width,
            row_height
        ));
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        crate::log_access(format!("proto=ssh ip={} event=shell", self.peer_ip));
        session.channel_success(channel)?;
        self.render_current(channel, session, None)?;
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.sessions.remove(&channel);
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data);
        crate::log_access(format!(
            "proto=ssh ip={} event=exec cmd=\"{}\"",
            self.peer_ip,
            crate::sanitize_log(&cmd, crate::MAX_LOG_LEN)
        ));
        session.channel_failure(channel)?;
        let _ = session.close(channel);
        self.sessions.remove(&channel);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        crate::log_access(format!(
            "proto=ssh ip={} event=subsystem name=\"{}\"",
            self.peer_ip,
            crate::sanitize_log(name, crate::MAX_LOG_LEN)
        ));
        session.channel_failure(channel)?;
        let _ = session.close(channel);
        self.sessions.remove(&channel);
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let mut ready_cmds: Vec<String> = Vec::new();
        let mut echo = Vec::new();

        if let Some(state) = self.sessions.get_mut(&channel) {
            for &b in data {
                if b == 0x03 && !matches!(state.esc, EscState::None) {
                    // Always allow Ctrl-C to abort an unterminated escape sequence.
                    state.esc = EscState::None;
                    state.last_was_cr = false;
                    if ready_cmds.len() < MAX_CMDS_PER_CHUNK {
                        ready_cmds.push("q".to_string());
                    }
                    continue;
                }
                match state.esc {
                    EscState::Start => {
                        match b {
                            b'[' | b'O' => {
                                state.esc = EscState::Csi;
                                continue;
                            }
                            b']' => {
                                state.esc = EscState::Osc { saw_esc: false };
                                continue;
                            }
                            _ => {
                                state.esc = EscState::None;
                                // Fall through so a lone ESC does not swallow the next byte.
                            }
                        }
                    }
                    EscState::Csi => {
                        if (0x40..=0x7e).contains(&b) {
                            state.esc = EscState::None;
                        }
                        continue;
                    }
                    EscState::Osc { saw_esc } => {
                        if b == 0x07 || b == 0x9c || (saw_esc && b == 0x5c) {
                            state.esc = EscState::None;
                        } else {
                            state.esc = EscState::Osc { saw_esc: b == 0x1b };
                        }
                        continue;
                    }
                    EscState::None => {}
                }
                match b {
                    0x1b => {
                        state.last_was_cr = false;
                        state.esc = EscState::Start;
                    }
                    b'\r' => {
                        state.last_was_cr = true;
                        let cmd = std::mem::take(&mut state.input_buf);
                        if ready_cmds.len() < MAX_CMDS_PER_CHUNK
                            && !(cmd.is_empty() && ready_cmds.last().is_some_and(String::is_empty))
                        {
                            echo.extend_from_slice(b"\r\n");
                            ready_cmds.push(cmd);
                        }
                    }
                    b'\n' => {
                        if std::mem::take(&mut state.last_was_cr) {
                            continue;
                        }
                        let cmd = std::mem::take(&mut state.input_buf);
                        if ready_cmds.len() < MAX_CMDS_PER_CHUNK
                            && !(cmd.is_empty() && ready_cmds.last().is_some_and(String::is_empty))
                        {
                            echo.extend_from_slice(b"\r\n");
                            ready_cmds.push(cmd);
                        }
                    }
                    0x03 => {
                        state.last_was_cr = false;
                        if ready_cmds.len() < MAX_CMDS_PER_CHUNK {
                            ready_cmds.push("q".to_string());
                        }
                    }
                    0x7f | 0x08 => {
                        state.last_was_cr = false;
                        if state.input_buf.pop().is_some() {
                            echo.extend_from_slice(b"\x08 \x08");
                        }
                    }
                    0x20..=0x7e if state.input_buf.len() < MAX_INPUT_BUF_LEN => {
                        state.last_was_cr = false;
                        state.input_buf.push(b as char);
                        echo.push(b);
                    }
                    _ => {
                        state.last_was_cr = false;
                    }
                }
            }
        }

        if !echo.is_empty() {
            session.data(channel, echo)?;
        }
        for cmd in ready_cmds {
            if !self.sessions.contains_key(&channel) {
                break;
            }
            crate::log_access(format!(
                "proto=ssh ip={} event=input cmd=\"{}\"",
                self.peer_ip,
                crate::sanitize_log(&cmd, crate::MAX_LOG_LEN)
            ));
            self.handle_command(channel, &cmd, session)?;
        }
        Ok(())
    }
}

pub async fn run_ssh(
    cfg: Arc<Config>,
    site: SiteHandle,
    addr: SocketAddr,
    base_url: String,
    global_sem: Arc<Semaphore>,
) -> std::io::Result<()> {
    let Some(key_path) = &cfg.ssh_host_key else {
        eprintln!("ssh     disabled (set ssh_host_key in config)");
        return Ok(());
    };
    if !key_path.is_file() {
        eprintln!("ssh     disabled (missing host key: {})", key_path.display());
        return Ok(());
    }

    let key = russh::keys::load_secret_key(key_path, None)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let mut ssh_cfg = SshConfig::default();
    ssh_cfg.inactivity_timeout = Some(std::time::Duration::from_secs(600));
    ssh_cfg.keys.push(key);
    let ssh_cfg = Arc::new(ssh_cfg);

    let ssh_sem = Arc::new(Semaphore::new(cfg.max_ssh_connections));
    let listener = TcpListener::bind(addr).await?;
    println!("ssh     listening on ssh://{addr}");

    loop {
        let (stream, peer_addr) = match listener.accept().await {
            Ok(pair) => {
                let _ = pair.0.set_nodelay(true);
                pair
            }
            Err(e) => {
                eprintln!("ssh accept error: {e}");
                continue;
            }
        };
        let Ok(global_permit) = Arc::clone(&global_sem).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let Ok(ssh_permit) = Arc::clone(&ssh_sem).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let peer_ip = peer_addr.ip().to_canonical().to_string();
        crate::log_access(format!("proto=ssh ip={peer_ip} connect"));
        let handler = SeshaoSshHandler {
            cfg: Arc::clone(&cfg),
            site: site.clone(),
            base_url: base_url.clone(),
            sessions: HashMap::new(),
            peer_ip,
        };
        let ssh_cfg = Arc::clone(&ssh_cfg);
        tokio::spawn(async move {
            let _global_permit = global_permit;
            let _ssh_permit = ssh_permit;
            if let Ok(session) = russh::server::run_stream(ssh_cfg, stream, handler).await {
                let _ = session.await;
            }
        });
    }
}
