use crate::render_ansi_route;
use russh::server::{
    Auth, ChannelOpenHandle, Config as SshConfig, Handler, Server as SshServer, Session,
    VerifiedPublicKey,
};
use russh::{Channel, ChannelId, Pty};
use seshao_garbagio::config::Config;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;

struct AnsiSessionState {
    current: String,
    history: Vec<String>,
    links: Vec<(usize, String, bool)>,
    input_buf: String,
}

impl AnsiSessionState {
    fn new() -> Self {
        Self {
            current: "/".to_string(),
            history: Vec::new(),
            links: Vec::new(),
            input_buf: String::new(),
        }
    }
}

#[derive(Clone)]
pub struct SeshaoSshServer {
    pub cfg: Arc<Config>,
    pub base_url: String,
}

impl SshServer for SeshaoSshServer {
    type Handler = SeshaoSshHandler;

    fn new_client(&mut self, _peer_addr: Option<SocketAddr>) -> Self::Handler {
        SeshaoSshHandler {
            cfg: Arc::clone(&self.cfg),
            base_url: self.base_url.clone(),
            sessions: HashMap::new(),
        }
    }
}

pub struct SeshaoSshHandler {
    cfg: Arc<Config>,
    base_url: String,
    sessions: HashMap<ChannelId, AnsiSessionState>,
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
            render_ansi_route(&self.cfg, &state.current, &self.base_url);
        let max_n = links.len();
        state.links = links;

        let base_sgr = seshao_garbagio::render::ansi::page_base_sgr(page_bg, page_fg);
        let mut frame = if page_bg.is_some() {
            format!("{base_sgr}\x1b[2J\x1b[H")
        } else {
            "\x1b[0m\x1b[2J\x1b[H".to_string()
        };
        frame.push_str(&out);
        if let Some(msg) = status_msg {
            if page_bg.is_some() {
                frame.push_str(&format!(
                    "{base_sgr}\x1b[K\r\n{base_sgr}\x1b[33m{msg}{base_sgr}\x1b[K\r\n"
                ));
            } else {
                frame.push_str(&format!("\r\n\x1b[33m{msg}\x1b[0m\r\n"));
            }
        }
        if page_bg.is_some() {
            frame.push_str(&format!(
                "{base_sgr}\x1b[K\r\n{base_sgr}\x1b[2m[{}]  1-{max_n}: link  |  b: back  |  r: reload  |  /path: go  |  q: quit{base_sgr}\x1b[K\r\n{base_sgr}> ",
                state.current
            ));
        } else {
            frame.push_str(&format!(
                "\r\n\x1b[2m[{}]  1-{max_n}: link  |  b: back  |  r: reload  |  /path: go  |  q: quit\x1b[0m\r\n> ",
                state.current
            ));
        }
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
            session.data(channel, b"\x1b[0mBye.\r\n".to_vec())?;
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
                let prev = std::mem::replace(&mut state.current, cmd.to_string());
                state.history.push(prev);
            } else if let Ok(idx) = cmd.parse::<usize>() {
                if let Some((_, target, is_internal)) =
                    state.links.iter().find(|(num, _, _)| *num == idx)
                {
                    if *is_internal {
                        let target = target.clone();
                        let prev = std::mem::replace(&mut state.current, target);
                        state.history.push(prev);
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
    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        _key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<russh::server::Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.sessions.insert(channel.id(), AnsiSessionState::new());
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        self.render_current(channel, session, None)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let mut ready_cmds = Vec::new();
        let mut echo = Vec::new();

        if let Some(state) = self.sessions.get_mut(&channel) {
            for &b in data {
                match b {
                    b'\r' | b'\n' => {
                        echo.extend_from_slice(b"\r\n");
                        let cmd = std::mem::take(&mut state.input_buf);
                        ready_cmds.push(cmd);
                    }
                    0x03 => {
                        // Ctrl-C
                        ready_cmds.push("q".to_string());
                    }
                    0x7f | 0x08 => {
                        // Backspace
                        if state.input_buf.pop().is_some() {
                            echo.extend_from_slice(b"\x08 \x08");
                        }
                    }
                    0x20..=0x7e => {
                        state.input_buf.push(b as char);
                        echo.push(b);
                    }
                    _ => {}
                }
            }
        }

        if !echo.is_empty() {
            session.data(channel, echo)?;
        }
        for cmd in ready_cmds {
            self.handle_command(channel, &cmd, session)?;
        }
        Ok(())
    }
}

pub async fn run_ssh(cfg: Arc<Config>, addr: SocketAddr, base_url: String) -> std::io::Result<()> {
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
    ssh_cfg.auth_rejection_time = std::time::Duration::from_secs(1);
    ssh_cfg.keys.push(key);
    let ssh_cfg = Arc::new(ssh_cfg);

    let listener = TcpListener::bind(addr).await?;
    println!("ssh     listening on ssh://{addr}");

    let mut server = SeshaoSshServer { cfg, base_url };
    let running = server.run_on_socket(ssh_cfg, &listener);
    running.await?;
    Ok(())
}
