//! RFC 2217, the Telnet Com Port Control Option: the server's half.
//!
//! A serial port over a socket, with the things a socket has no wire for:
//! the modem's lines one way (DCD, CTS, DSR, RI, as NOTIFY-MODEMSTATE) and
//! the program's the other (DTR and RTS, as SET-CONTROL). It is what
//! com0com's `com2tcp-rfc2217`, HW VSP, `ttynvt`, `socat` front ends and
//! pyserial's `rfc2217://` all speak, and so it is how a program that wants
//! a COM port or a `/dev/tty` gets this modem on one.
//!
//! The clause numbers are RFC 2217's. The rate, the character size, the
//! parity and the stop bits are taken and given back as they were set, and
//! change nothing: there is no UART here for them to be the settings of.

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;

/// RFC 856: eight bits each way, and no CR NUL.
const BINARY: u8 = 0;
/// RFC 858.
const SGA: u8 = 3;
/// RFC 2217 2.
const COM_PORT: u8 = 44;

/// What the server adds to a command to answer it (RFC 2217 2).
const ANSWER: u8 = 100;

const SIGNATURE: u8 = 0;
const SET_BAUDRATE: u8 = 1;
const SET_DATASIZE: u8 = 2;
const SET_PARITY: u8 = 3;
const SET_STOPSIZE: u8 = 4;
const SET_CONTROL: u8 = 5;
const NOTIFY_MODEMSTATE: u8 = 7;
const FLOWCONTROL_SUSPEND: u8 = 8;
const FLOWCONTROL_RESUME: u8 = 9;
const SET_LINESTATE_MASK: u8 = 10;
const SET_MODEMSTATE_MASK: u8 = 11;
const PURGE_DATA: u8 = 12;

/// The modem state octet of NOTIFY-MODEMSTATE (RFC 2217 3, clause 7).
pub mod state {
    pub const DCD: u8 = 0x80;
    pub const RI: u8 = 0x40;
    pub const DSR: u8 = 0x20;
    pub const CTS: u8 = 0x10;
    pub const DELTA_DCD: u8 = 0x08;
    pub const TRAILING_RI: u8 = 0x04;
    pub const DELTA_DSR: u8 = 0x02;
    pub const DELTA_CTS: u8 = 0x01;
}

/// The longest subnegotiation kept. A signature is the only long one.
const SUB_MOST: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parse {
    Data,
    Iac,
    Verb(u8),
    Sub,
    SubIac,
}

/// One client on the port.
#[derive(Debug)]
pub struct Port {
    parse: Parse,
    sub: Vec<u8>,
    /// Options this end has said WILL to, and ones it has said DO to, by
    /// number: said once, and not again when the client's own word for the
    /// same thing arrives.
    we_will: [bool; 256],
    we_do: [bool; 256],
    /// The client's DTR, as last set. On until told: a port that is open is
    /// a program that is there.
    pub dtr: bool,
    /// The client's RTS, as last set.
    pub rts: bool,
    /// The client asked this end to stop sending (FLOWCONTROL-SUSPEND).
    pub suspended: bool,
    baud: u32,
    datasize: u8,
    parity: u8,
    stopsize: u8,
    flow: u8,
    modem_mask: u8,
    /// The lines as last told, without the delta bits.
    told: Option<u8>,
    /// Whether the client has agreed to the option at all. Before that a
    /// subnegotiation would be noise to it.
    active: bool,
    /// What the client set, in words, for the log.
    pub notes: Vec<String>,
}

impl Default for Port {
    fn default() -> Self {
        Self::new()
    }
}

impl Port {
    pub fn new() -> Self {
        Self {
            parse: Parse::Data,
            sub: Vec::new(),
            we_will: [false; 256],
            we_do: [false; 256],
            dtr: true,
            rts: true,
            suspended: false,
            baud: 115_200,
            datasize: 8,
            // RFC 2217 3: parity 1 is NONE, stop size 1 is one stop bit,
            // control 1 is no flow control.
            parity: 1,
            stopsize: 1,
            flow: 1,
            modem_mask: 255,
            told: None,
            active: false,
            notes: Vec::new(),
        }
    }

    /// What goes to a client as it connects: the option offered both ways,
    /// and eight bits each way. A client that speaks first says the same
    /// things, and neither is answered twice.
    pub fn greeting(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for opt in [COM_PORT, BINARY, SGA] {
            self.we_do[opt as usize] = true;
            out.extend_from_slice(&[IAC, DO, opt]);
        }
        for opt in [COM_PORT, BINARY, SGA] {
            self.we_will[opt as usize] = true;
            out.extend_from_slice(&[IAC, WILL, opt]);
        }
        out
    }

    /// Whether the client has agreed to the option.
    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.active
    }

    /// The rate the client set, which is its business and not the line's.
    #[cfg(test)]
    pub fn baud(&self) -> u32 {
        self.baud
    }

    /// Bytes from the client: data to `data`, anything owed to `reply`.
    pub fn feed(&mut self, bytes: &[u8], data: &mut Vec<u8>, reply: &mut Vec<u8>) {
        for &b in bytes {
            self.parse = match self.parse {
                Parse::Data => {
                    if b == IAC {
                        Parse::Iac
                    } else {
                        data.push(b);
                        Parse::Data
                    }
                }
                Parse::Iac => match b {
                    IAC => {
                        data.push(IAC);
                        Parse::Data
                    }
                    WILL | WONT | DO | DONT => Parse::Verb(b),
                    SB => {
                        self.sub.clear();
                        Parse::Sub
                    }
                    _ => Parse::Data,
                },
                Parse::Verb(verb) => {
                    self.option(verb, b, reply);
                    Parse::Data
                }
                Parse::Sub => {
                    if b == IAC {
                        Parse::SubIac
                    } else {
                        if self.sub.len() < SUB_MOST {
                            self.sub.push(b);
                        }
                        Parse::Sub
                    }
                }
                Parse::SubIac => match b {
                    SE => {
                        let sub = std::mem::take(&mut self.sub);
                        self.subnegotiation(&sub, reply);
                        Parse::Data
                    }
                    // A doubled IAC is the value 255, in a rate for one.
                    IAC => {
                        if self.sub.len() < SUB_MOST {
                            self.sub.push(IAC);
                        }
                        Parse::Sub
                    }
                    _ => Parse::Sub,
                },
            };
        }
    }

    fn option(&mut self, verb: u8, opt: u8, reply: &mut Vec<u8>) {
        let ours = matches!(opt, COM_PORT | BINARY | SGA);
        let at = opt as usize;
        match verb {
            // The client offers to do it itself: for the com port option
            // that is the client's half of RFC 2217 2, "IAC WILL
            // COM-PORT-OPTION".
            WILL if ours => {
                if !self.we_do[at] {
                    self.we_do[at] = true;
                    reply.extend_from_slice(&[IAC, DO, opt]);
                }
                if opt == COM_PORT {
                    self.active = true;
                }
            }
            WILL => reply.extend_from_slice(&[IAC, DONT, opt]),
            DO if ours => {
                if !self.we_will[at] {
                    self.we_will[at] = true;
                    reply.extend_from_slice(&[IAC, WILL, opt]);
                }
                if opt == COM_PORT {
                    self.active = true;
                }
            }
            DO => reply.extend_from_slice(&[IAC, WONT, opt]),
            // Taken back: agreed to, once, if it had been agreed.
            WONT | DONT => {
                let (had, word) = if verb == WONT { (&mut self.we_do[at], DONT) } else { (&mut self.we_will[at], WONT) };
                if std::mem::take(had) {
                    reply.extend_from_slice(&[IAC, word, opt]);
                }
            }
            _ => {}
        }
    }

    fn subnegotiation(&mut self, sub: &[u8], reply: &mut Vec<u8>) {
        let [COM_PORT, command, value @ ..] = sub else { return };
        // A client that sends commands has the option, whatever was or was
        // not said first.
        self.active = true;
        let one = value.first().copied();
        match *command {
            SIGNATURE => {
                // 3, clause 0: with no text it asks for this end's.
                if value.is_empty() {
                    answer(reply, SIGNATURE, concat!("BinModem ", env!("CARGO_PKG_VERSION")).as_bytes());
                }
            }
            SET_BAUDRATE => {
                if let [a, b, c, d] = *value {
                    let asked = u32::from_be_bytes([a, b, c, d]);
                    // Nought asks what it is.
                    if asked != 0 && asked != self.baud {
                        self.baud = asked;
                        self.notes.push(format!("{asked} bit/s"));
                    }
                }
                answer(reply, SET_BAUDRATE, &self.baud.to_be_bytes());
            }
            SET_DATASIZE => {
                set(&mut self.datasize, one);
                answer(reply, SET_DATASIZE, &[self.datasize]);
            }
            SET_PARITY => {
                set(&mut self.parity, one);
                answer(reply, SET_PARITY, &[self.parity]);
            }
            SET_STOPSIZE => {
                set(&mut self.stopsize, one);
                answer(reply, SET_STOPSIZE, &[self.stopsize]);
            }
            SET_CONTROL => {
                let said = match one.unwrap_or(0) {
                    // Flow control: asked, or set to none, XON/XOFF or
                    // hardware.
                    0 => self.flow,
                    v @ 1..=3 => {
                        self.flow = v;
                        v
                    }
                    // BREAK: asked (it is off), on, off. There is no line
                    // state here for a break to be.
                    4 | 6 => 6,
                    5 => 5,
                    7 => {
                        if self.dtr {
                            8
                        } else {
                            9
                        }
                    }
                    8 => {
                        self.dtr = true;
                        8
                    }
                    9 => {
                        self.dtr = false;
                        9
                    }
                    10 => {
                        if self.rts {
                            11
                        } else {
                            12
                        }
                    }
                    11 => {
                        self.rts = true;
                        11
                    }
                    12 => {
                        self.rts = false;
                        12
                    }
                    // Inbound flow control, asked: none.
                    13 => 14,
                    v => v,
                };
                answer(reply, SET_CONTROL, &[said]);
            }
            FLOWCONTROL_SUSPEND => self.suspended = true,
            FLOWCONTROL_RESUME => self.suspended = false,
            SET_LINESTATE_MASK => answer(reply, SET_LINESTATE_MASK, &[one.unwrap_or(0)]),
            SET_MODEMSTATE_MASK => {
                self.modem_mask = one.unwrap_or(255);
                answer(reply, SET_MODEMSTATE_MASK, &[self.modem_mask]);
            }
            // Answered, and nothing emptied: what waits here is the modem's
            // answers to commands, and a client that purges as it opens the
            // port (most do) does not mean those.
            PURGE_DATA => answer(reply, PURGE_DATA, &[one.unwrap_or(0)]),
            _ => {}
        }
    }

    /// Data for the client, with any 255 doubled.
    pub fn encode(bytes: &[u8], out: &mut Vec<u8>) {
        for &b in bytes {
            if b == IAC {
                out.push(IAC);
            }
            out.push(b);
        }
    }

    /// Tell the client the modem's lines, if one it asked to hear of changed.
    ///
    /// DSR is on for as long as the client is: the modem is there.
    pub fn lines(&mut self, cts: bool, dcd: bool, ri: bool, out: &mut Vec<u8>) {
        if !self.active {
            return;
        }
        let now = state::DSR
            | if cts { state::CTS } else { 0 }
            | if dcd { state::DCD } else { 0 }
            | if ri { state::RI } else { 0 };
        let before = self.told;
        if before == Some(now) {
            return;
        }
        self.told = Some(now);
        let was = before.unwrap_or(0);
        let changed = was ^ now;
        let mut delta = 0;
        if changed & state::CTS != 0 {
            delta |= state::DELTA_CTS;
        }
        if changed & state::DSR != 0 {
            delta |= state::DELTA_DSR;
        }
        if changed & state::DCD != 0 {
            delta |= state::DELTA_DCD;
        }
        // The trailing edge of a ring is the one that has a bit.
        if was & state::RI != 0 && now & state::RI == 0 {
            delta |= state::TRAILING_RI;
        }
        // 3, clause 11: the mask chooses which changes are worth a message.
        // The first one says where the lines stand, whatever the mask.
        if before.is_some() && (changed | delta) & self.modem_mask == 0 {
            return;
        }
        answer(out, NOTIFY_MODEMSTATE, &[now | delta]);
    }
}

fn set(slot: &mut u8, asked: Option<u8>) {
    // Nought asks what it is.
    if let Some(v) = asked.filter(|&v| v != 0) {
        *slot = v;
    }
}

/// `IAC SB COM-PORT-OPTION <command + 100> <value> IAC SE`.
fn answer(out: &mut Vec<u8>, command: u8, value: &[u8]) {
    out.extend_from_slice(&[IAC, SB, COM_PORT, command + ANSWER]);
    Port::encode(value, out);
    out.extend_from_slice(&[IAC, SE]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(command: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![IAC, SB, COM_PORT, command];
        Port::encode(value, &mut out);
        out.extend_from_slice(&[IAC, SE]);
        out
    }

    fn fed(port: &mut Port, bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let (mut data, mut reply) = (Vec::new(), Vec::new());
        port.feed(bytes, &mut data, &mut reply);
        (data, reply)
    }

    #[test]
    fn the_option_is_agreed_once_whoever_speaks_first() {
        // This end first: the client's WILL is then an answer, not a question.
        let mut port = Port::new();
        let greeting = port.greeting();
        assert!(greeting.windows(3).any(|w| w == [IAC, DO, COM_PORT]));
        let (_, reply) = fed(&mut port, &[IAC, WILL, COM_PORT, IAC, DO, BINARY, IAC, WILL, BINARY]);
        assert!(reply.is_empty(), "answered what was already agreed: {reply:?}");
        assert!(port.active());

        // The client first.
        let mut port = Port::new();
        let (_, reply) = fed(&mut port, &[IAC, WILL, COM_PORT]);
        assert_eq!(reply, [IAC, DO, COM_PORT]);
        assert!(port.active());
        // And what is not offered here is refused.
        let (_, reply) = fed(&mut port, &[IAC, WILL, 31, IAC, DO, 24]);
        assert_eq!(reply, [IAC, DONT, 31, IAC, WONT, 24]);
    }

    #[test]
    fn a_rate_is_taken_and_given_back() {
        let mut port = Port::new();
        let (_, reply) = fed(&mut port, &sub(SET_BAUDRATE, &57_600u32.to_be_bytes()));
        assert_eq!(reply, sub(SET_BAUDRATE + ANSWER, &57_600u32.to_be_bytes()));
        assert_eq!(port.baud(), 57_600);
        // Nought asks what it is.
        let (_, reply) = fed(&mut port, &sub(SET_BAUDRATE, &[0, 0, 0, 0]));
        assert_eq!(reply, sub(SET_BAUDRATE + ANSWER, &57_600u32.to_be_bytes()));
        // A rate with 255 in it, which the wire doubles: 0x0000FF00.
        let (_, reply) = fed(&mut port, &sub(SET_BAUDRATE, &65_280u32.to_be_bytes()));
        assert_eq!(port.baud(), 65_280);
        assert_eq!(reply, [IAC, SB, COM_PORT, 101, 0, 0, IAC, IAC, 0, IAC, SE]);
    }

    #[test]
    fn dtr_and_rts_are_the_clients_to_set() {
        let mut port = Port::new();
        assert!(port.dtr && port.rts);
        let (_, reply) = fed(&mut port, &sub(SET_CONTROL, &[9]));
        assert!(!port.dtr);
        assert_eq!(reply, sub(SET_CONTROL + ANSWER, &[9]));
        let (_, reply) = fed(&mut port, &sub(SET_CONTROL, &[7]));
        assert_eq!(reply, sub(SET_CONTROL + ANSWER, &[9]), "asked, DTR is off");
        fed(&mut port, &sub(SET_CONTROL, &[8]));
        fed(&mut port, &sub(SET_CONTROL, &[12]));
        assert!(port.dtr && !port.rts);
    }

    #[test]
    fn data_is_eight_bits_wide_around_the_commands() {
        let mut port = Port::new();
        let mut bytes = vec![b'A', IAC, IAC, b'T'];
        bytes.extend(sub(SET_DATASIZE, &[8]));
        bytes.push(b'\r');
        // A CR is a CR and a NUL a NUL: this is not a terminal.
        bytes.extend_from_slice(&[0, b'\n']);
        let (data, reply) = fed(&mut port, &bytes);
        assert_eq!(data, [b'A', 255, b'T', b'\r', 0, b'\n']);
        assert_eq!(reply, sub(SET_DATASIZE + ANSWER, &[8]));
        // Split anywhere, it is the same.
        let mut port = Port::new();
        let (mut data, mut reply) = (Vec::new(), Vec::new());
        for b in &bytes {
            port.feed(&[*b], &mut data, &mut reply);
        }
        assert_eq!(data, [b'A', 255, b'T', b'\r', 0, b'\n']);
    }

    #[test]
    fn the_lines_are_told_when_they_change() {
        let mut port = Port::new();
        let mut out = Vec::new();
        port.lines(true, false, false, &mut out);
        assert!(out.is_empty(), "nothing before the option is agreed");
        fed(&mut port, &[IAC, WILL, COM_PORT]);
        port.lines(true, false, false, &mut out);
        // Where they stand, with the deltas from nothing.
        assert_eq!(out, sub(NOTIFY_MODEMSTATE + ANSWER, &[state::DSR | state::CTS | state::DELTA_DSR | state::DELTA_CTS]));
        out.clear();
        port.lines(true, false, false, &mut out);
        assert!(out.is_empty(), "said once");
        port.lines(true, true, false, &mut out);
        assert_eq!(out, sub(NOTIFY_MODEMSTATE + ANSWER, &[state::DSR | state::CTS | state::DCD | state::DELTA_DCD]));
        out.clear();
        // A ring, and its end.
        port.lines(true, true, true, &mut out);
        port.lines(true, true, false, &mut out);
        let ring = sub(NOTIFY_MODEMSTATE + ANSWER, &[state::DSR | state::CTS | state::DCD | state::RI]);
        let rung = sub(NOTIFY_MODEMSTATE + ANSWER, &[state::DSR | state::CTS | state::DCD | state::TRAILING_RI]);
        assert_eq!(out, [ring, rung].concat());
    }

    #[test]
    fn a_mask_chooses_what_is_told() {
        let mut port = Port::new();
        fed(&mut port, &[IAC, WILL, COM_PORT]);
        let mut out = Vec::new();
        port.lines(true, false, false, &mut out);
        // Only carrier, and its delta.
        let (_, reply) = fed(&mut port, &sub(SET_MODEMSTATE_MASK, &[state::DCD | state::DELTA_DCD]));
        assert_eq!(reply, sub(SET_MODEMSTATE_MASK + ANSWER, &[state::DCD | state::DELTA_DCD]));
        out.clear();
        port.lines(false, false, false, &mut out);
        assert!(out.is_empty(), "CTS was not asked for");
        port.lines(false, true, false, &mut out);
        assert!(!out.is_empty(), "carrier was");
    }

    #[test]
    fn it_says_what_it_is() {
        let mut port = Port::new();
        let (_, reply) = fed(&mut port, &sub(SIGNATURE, &[]));
        assert!(reply.windows(8).any(|w| w == b"BinModem"), "{reply:?}");
    }
}
