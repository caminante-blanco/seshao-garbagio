//! Minimal RFC 854 Telnet IAC state machine for port 23 ANSI sessions.
//!
//! Only replies to `IAC` (`0xFF`) commands *after* the client sends one, so raw TCP
//! clients (`nc`, scripts) receive pure ANSI output with zero negotiation noise.

pub const IAC: u8 = 255;
pub const DONT: u8 = 254;
pub const DO: u8 = 253;
pub const WONT: u8 = 252;
pub const WILL: u8 = 251;
pub const SB: u8 = 250;
pub const SE: u8 = 240;
pub const NOP: u8 = 241;
pub const EC: u8 = 247; // Erase Character
pub const EL: u8 = 248; // Erase Line
pub const IP: u8 = 244; // Interrupt Process
pub const AYT: u8 = 246; // Are You There

pub const OPT_ECHO: u8 = 1;
pub const OPT_SGA: u8 = 3; // Suppress Go Ahead
pub const OPT_TTYPE: u8 = 24; // Terminal Type
pub const OPT_NAWS: u8 = 31; // Negotiate About Window Size

const MAX_SB_LEN: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelnetEvent {
    Data(u8),
    EraseChar,
    EraseLine,
    Interrupt,
    AreYouThere,
    WindowSize(u16, u16),
}

#[derive(Debug, Clone)]
enum State {
    Normal,
    Iac,
    Negotiate(u8),
    Subneg(Vec<u8>),
    SubnegIac(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct TelnetParser {
    state: State,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    sga_sent: bool,
    naws_sent: bool,
}

impl Default for TelnetParser {
    fn default() -> Self {
        Self::new()
    }
}

impl TelnetParser {
    pub fn new() -> Self {
        Self {
            state: State::Normal,
            cols: None,
            rows: None,
            sga_sent: false,
            naws_sent: false,
        }
    }

    /// Feed raw bytes from the TCP socket. Returns parsed application events plus any
    /// RFC 854 `IAC` reply bytes to write back to the client.
    pub fn feed(&mut self, input: &[u8]) -> (Vec<TelnetEvent>, Vec<u8>) {
        let mut events = Vec::new();
        let mut replies = Vec::new();

        for &b in input {
            let state = std::mem::replace(&mut self.state, State::Normal);
            match state {
                State::Normal => {
                    if b == IAC {
                        self.state = State::Iac;
                    } else {
                        events.push(TelnetEvent::Data(b));
                        self.state = State::Normal;
                    }
                }
                State::Iac => match b {
                    IAC => {
                        events.push(TelnetEvent::Data(IAC));
                        self.state = State::Normal;
                    }
                    WILL | WONT | DO | DONT => {
                        self.state = State::Negotiate(b);
                    }
                    SB => {
                        self.state = State::Subneg(Vec::new());
                    }
                    EC => {
                        events.push(TelnetEvent::EraseChar);
                        self.state = State::Normal;
                    }
                    EL => {
                        events.push(TelnetEvent::EraseLine);
                        self.state = State::Normal;
                    }
                    IP => {
                        events.push(TelnetEvent::Interrupt);
                        self.state = State::Normal;
                    }
                    AYT => {
                        events.push(TelnetEvent::AreYouThere);
                        self.state = State::Normal;
                    }
                    NOP | SE => {
                        self.state = State::Normal;
                    }
                    _ => {
                        self.state = State::Normal;
                    }
                },
                State::Negotiate(cmd) => {
                    self.handle_negotiate(cmd, b, &mut replies);
                    self.state = State::Normal;
                }
                State::Subneg(mut buf) => {
                    if b == IAC {
                        self.state = State::SubnegIac(buf);
                    } else {
                        if buf.len() < MAX_SB_LEN {
                            buf.push(b);
                        }
                        self.state = State::Subneg(buf);
                    }
                }
                State::SubnegIac(mut buf) => {
                    if b == SE {
                        self.handle_subneg(&buf, &mut events);
                        self.state = State::Normal;
                    } else if b == IAC {
                        if buf.len() < MAX_SB_LEN {
                            buf.push(IAC);
                        }
                        self.state = State::Subneg(buf);
                    } else {
                        self.state = State::Normal;
                    }
                }
            }
        }

        (events, replies)
    }

    fn handle_negotiate(&mut self, cmd: u8, opt: u8, replies: &mut Vec<u8>) {
        match (cmd, opt) {
            (DO, OPT_SGA) => {
                if !self.sga_sent {
                    replies.extend_from_slice(&[IAC, WILL, OPT_SGA]);
                    self.sga_sent = true;
                }
            }
            (DO, OPT_ECHO) => {
                // Keep client-side local echo so line editing works identically in telnet and nc.
                replies.extend_from_slice(&[IAC, WONT, OPT_ECHO]);
            }
            (DO, other) => {
                replies.extend_from_slice(&[IAC, WONT, other]);
            }
            (WILL, OPT_NAWS) => {
                if !self.naws_sent {
                    replies.extend_from_slice(&[IAC, DO, OPT_NAWS]);
                    self.naws_sent = true;
                }
            }
            (WILL, OPT_SGA) => {
                if !self.sga_sent {
                    replies.extend_from_slice(&[IAC, DO, OPT_SGA]);
                    self.sga_sent = true;
                }
            }
            (WILL, OPT_TTYPE) => {
                replies.extend_from_slice(&[IAC, DONT, OPT_TTYPE]);
            }
            (WILL, other) => {
                replies.extend_from_slice(&[IAC, DONT, other]);
            }
            // Ignore WONT/DONT acknowledgements to avoid negotiation loops.
            (WONT | DONT, _) => {}
            _ => {}
        }
    }

    fn handle_subneg(&mut self, buf: &[u8], events: &mut Vec<TelnetEvent>) {
        if let [OPT_NAWS, wh, wl, hh, hl] = buf {
            let w = u16::from_be_bytes([*wh, *wl]);
            let h = u16::from_be_bytes([*hh, *hl]);
            if w > 0 && h > 0 {
                self.cols = Some(w);
                self.rows = Some(h);
                events.push(TelnetEvent::WindowSize(w, h));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_iac_negotiation_and_naws_subneg() {
        let mut p = TelnetParser::new();
        let raw = [
            IAC, DO, OPT_SGA,
            IAC, DO, OPT_ECHO,
            IAC, WILL, OPT_NAWS,
            IAC, SB, OPT_NAWS, 0, 100, 0, 40, IAC, SE,
            b'2', b'\r', b'\n',
        ];
        let (events, replies) = p.feed(&raw);
        assert_eq!(
            replies,
            vec![
                IAC, WILL, OPT_SGA,
                IAC, WONT, OPT_ECHO,
                IAC, DO, OPT_NAWS,
            ]
        );
        assert_eq!(p.cols, Some(100));
        assert_eq!(p.rows, Some(40));
        assert_eq!(
            events,
            vec![
                TelnetEvent::WindowSize(100, 40),
                TelnetEvent::Data(b'2'),
                TelnetEvent::Data(b'\r'),
                TelnetEvent::Data(b'\n'),
            ]
        );
    }

    #[test]
    fn plain_tcp_input_emits_no_replies() {
        let mut p = TelnetParser::new();
        let (events, replies) = p.feed(b"/s/index\n");
        assert!(replies.is_empty());
        assert_eq!(events.len(), 9);
    }
}
