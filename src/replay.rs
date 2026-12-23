//! Making a session's history safe to play into a terminal again.
//!
//! History holds more than what was drawn. Played back verbatim, it rings every old
//! bell, posts every old notification, overwrites the clipboard, and repeats every
//! question a program asked its terminal. The terminal answers those again, and the
//! answers arrive as input to whatever is running now. `ReplayFilter` drops all of
//! that and passes everything else through untouched.

const BEL: u8 = 0x07;
const ENQ: u8 = 0x05;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Ground,
    Escape,
    Csi,
    /// An OSC, DCS, APC, PM or SOS string, up to its terminator.
    Str,
    /// An ESC inside a string: its terminator if a backslash follows.
    StrEscape,
}

/// Filters a byte stream that may be split anywhere, including inside a sequence.
pub struct ReplayFilter {
    state: State,
    /// The sequence being read, from its ESC.
    pending: Vec<u8>,
}

impl Default for ReplayFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayFilter {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            pending: Vec::new(),
        }
    }

    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for &b in data {
            self.byte(b, &mut out);
        }
        out
    }

    /// The history ended. A sequence cut off by its end continues in the live output,
    /// so what was held back of it goes through as it is.
    pub fn finish(&mut self) -> Vec<u8> {
        self.state = State::Ground;
        std::mem::take(&mut self.pending)
    }

    fn byte(&mut self, b: u8, out: &mut Vec<u8>) {
        match self.state {
            State::Ground => match b {
                ESC => self.begin(),
                BEL | ENQ => {}
                _ => out.push(b),
            },
            State::Escape => match b {
                ESC => {
                    out.append(&mut self.pending);
                    self.begin();
                }
                b'[' => self.enter(State::Csi, b),
                b']' | b'P' | b'_' | b'^' | b'X' => self.enter(State::Str, b),
                BEL | ENQ => {}
                _ => {
                    self.pending.push(b);
                    // Intermediates, as in ESC ( B, come before the final byte.
                    if !(0x20..=0x2f).contains(&b) {
                        self.pass(out);
                    }
                }
            },
            State::Csi => match b {
                ESC => {
                    out.append(&mut self.pending);
                    self.begin();
                }
                BEL | ENQ => {}
                CAN | SUB => {
                    self.pending.push(b);
                    self.pass(out);
                }
                0x40..=0x7e => {
                    self.pending.push(b);
                    if csi_has_side_effect(&self.pending) {
                        self.drop_pending();
                    } else {
                        self.pass(out);
                    }
                }
                _ => self.pending.push(b),
            },
            State::Str => match b {
                ESC => self.enter(State::StrEscape, b),
                CAN | SUB => {
                    self.pending.push(b);
                    self.pass(out);
                }
                // Only an OSC may end with a BEL.
                BEL if self.pending[1] == b']' => {
                    self.pending.push(b);
                    self.end_string(1, out);
                }
                _ => self.pending.push(b),
            },
            State::StrEscape => {
                if b == b'\\' {
                    self.pending.push(b);
                    self.end_string(2, out);
                } else {
                    // Not a terminator: the string is abandoned and this ESC starts
                    // something new.
                    self.pending.pop();
                    out.append(&mut self.pending);
                    self.begin();
                    self.byte(b, out);
                }
            }
        }
    }

    fn begin(&mut self) {
        self.pending.clear();
        self.pending.push(ESC);
        self.state = State::Escape;
    }

    fn enter(&mut self, state: State, b: u8) {
        self.pending.push(b);
        self.state = state;
    }

    fn pass(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.pending);
        self.state = State::Ground;
    }

    fn drop_pending(&mut self) {
        self.pending.clear();
        self.state = State::Ground;
    }

    /// A string is complete. Its terminator is the last TERMINATOR bytes.
    fn end_string(&mut self, terminator: usize, out: &mut Vec<u8>) {
        let body = &self.pending[2..self.pending.len() - terminator];
        match self.pending[1] {
            b']' if osc_has_side_effect(body) => self.drop_pending(),
            // XTGETTCAP and DECRQSS.
            b'P' if body.starts_with(b"+q") || body.starts_with(b"$q") => self.drop_pending(),
            b'_' if body.first() == Some(&b'G') => {
                if let Some(quiet) = quiet_graphics(&body[1..]) {
                    out.extend_from_slice(b"\x1b_G");
                    out.extend_from_slice(&quiet);
                    out.extend_from_slice(b"\x1b\\");
                }
                self.drop_pending();
            }
            _ => self.pass(out),
        }
    }
}

/// Whether a whole CSI sequence asks the terminal for a reply.
fn csi_has_side_effect(sequence: &[u8]) -> bool {
    let last = sequence.len() - 1;
    let body = &sequence[2..last];
    let private = body.first().copied().filter(|b| (0x3c..=0x3f).contains(b));
    let intermediate = body.last().copied().filter(|b| (0x20..=0x2f).contains(b));
    match (sequence[last], private, intermediate) {
        // Device attributes, primary, secondary and tertiary.
        (b'c', None | Some(b'>') | Some(b'='), None) => true,
        // Device status, the cursor's position among it. With '>' it sets key options.
        (b'n', None | Some(b'?'), None) => true,
        // Whether a mode is set.
        (b'p', _, Some(b'$')) => true,
        // The terminal's name and version.
        (b'q', Some(b'>'), None) => true,
        // The keyboard protocol's flags.
        (b'u', Some(b'?'), None) => true,
        // Terminal parameters, and a checksum of the screen.
        (b'x', None, None) | (b'y', _, Some(b'*')) => true,
        // Reports of the window's state, size and title.
        (b't', None, None) => {
            let first = body.split(|b| *b == b';').next().unwrap_or(&[]);
            matches!(
                first,
                b"11" | b"13" | b"14" | b"15" | b"16" | b"18" | b"19" | b"20" | b"21"
            )
        }
        _ => false,
    }
}

/// Whether an OSC asks a question, notifies, or touches the clipboard.
fn osc_has_side_effect(body: &[u8]) -> bool {
    let mut fields = body.split(|b| *b == b';');
    match fields.next().unwrap_or(&[]) {
        // The clipboard.
        b"52" | b"5522" => true,
        // Notifications. OSC 9;4 is a progress bar, which is state.
        b"9" => fields.next() != Some(b"4"),
        b"99" | b"777" => true,
        // Colors, asked for with "?".
        b"4" | b"5" | b"10" | b"11" | b"12" | b"13" | b"14" | b"15" | b"16" | b"17" | b"18"
        | b"19" => fields.any(|f| f == b"?"),
        b"21" => fields.any(|f| f.ends_with(b"=?")),
        _ => false,
    }
}

/// A kitty graphics command that gets no reply, or None for one that is only a question.
fn quiet_graphics(body: &[u8]) -> Option<Vec<u8>> {
    let split = body.iter().position(|b| *b == b';').unwrap_or(body.len());
    let (control, payload) = body.split_at(split);
    let mut quiet = b"q=2".to_vec();
    for key in control.split(|b| *b == b',') {
        if key == b"a=q" {
            return None;
        }
        if !key.is_empty() && !key.starts_with(b"q=") {
            quiet.push(b',');
            quiet.extend_from_slice(key);
        }
    }
    quiet.extend_from_slice(payload);
    Some(quiet)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Filter INPUT whole and one byte at a time, which must agree.
    fn filtered(input: &[u8]) -> Vec<u8> {
        let mut whole = ReplayFilter::new();
        let mut out = whole.feed(input);
        out.extend(whole.finish());
        let mut split = ReplayFilter::new();
        let mut pieces = Vec::new();
        for b in input {
            pieces.extend(split.feed(&[*b]));
        }
        pieces.extend(split.finish());
        assert_eq!(out, pieces, "splitting the input changed the result");
        out
    }

    fn passes(input: &[u8]) {
        assert_eq!(
            filtered(input),
            input,
            "{:?}",
            String::from_utf8_lossy(input)
        );
    }

    fn drops(sequence: &[u8]) {
        let input = [b"a", sequence, b"b"].concat();
        assert_eq!(
            filtered(&input),
            b"ab",
            "{:?}",
            String::from_utf8_lossy(sequence)
        );
    }

    #[test]
    fn drawing_passes_untouched() {
        passes("plain text, café 🐧\r\n".as_bytes());
        passes(b"\x1b[1;31mred\x1b[0m\x1b[2J\x1b[10;20H\x1b[K");
        passes(b"\x1b[?1049h\x1b[?2004h\x1b[?1006h\x1b[>1u\x1b[<u\x1b[=5;1u");
        passes(b"\x1b(B\x1b7\x1b8\x1b=\x1bc\x1b[!p\x1b[2 q\x1b[>4;2m\x1b[>4n\x1b[?1c");
        passes(b"\x1b]0;a title\x07\x1b]8;;https://x.y/?a=b\x1b\\link\x1b]8;;\x1b\\");
        passes(b"\x1b]9;4;1;50\x1b\\\x1b]11;#112233\x07\x1b]133;A\x07");
        passes(b"\x1bPq#0;2;0;0;0~-\x1b\\\x1b[22;0t\x1b[23;0t");
    }

    #[test]
    fn questions_are_not_asked_again() {
        for question in [
            &b"\x1b[c"[..],
            b"\x1b[0c",
            b"\x1b[>c",
            b"\x1b[=c",
            b"\x1b[5n",
            b"\x1b[6n",
            b"\x1b[?6n",
            b"\x1b[?996n",
            b"\x1b[?2026$p",
            b"\x1b[4$p",
            b"\x1b[>q",
            b"\x1b[>0q",
            b"\x1b[?u",
            b"\x1b[14t",
            b"\x1b[18t",
            b"\x1b[21t",
            b"\x1b]10;?\x07",
            b"\x1b]11;?\x1b\\",
            b"\x1b]4;1;?\x07",
            b"\x1bP+q544e\x1b\\",
            b"\x1bP$qm\x1b\\",
            b"\x1b_Gi=1,a=q;AAAA\x1b\\",
            b"\x05",
        ] {
            drops(question);
        }
    }

    #[test]
    fn nothing_rings_notifies_or_copies_again() {
        drops(b"\x07");
        drops(b"\x1b]9;done\x07");
        drops(b"\x1b]777;notify;title;body\x1b\\");
        drops(b"\x1b]99;i=1;hello\x1b\\");
        drops(b"\x1b]52;c;aGVsbG8=\x07");
        // A bell inside a sequence rings without ending it.
        assert_eq!(filtered(b"\x1b[3\x071m"), b"\x1b[31m");
    }

    #[test]
    fn images_are_drawn_without_a_reply() {
        assert_eq!(
            filtered(b"\x1b_Ga=T,f=100,q=1,i=7;QUJD\x1b\\"),
            b"\x1b_Gq=2,a=T,f=100,i=7;QUJD\x1b\\"
        );
        assert_eq!(
            filtered(b"\x1b_Gm=0;QUJD\x1b\\"),
            b"\x1b_Gq=2,m=0;QUJD\x1b\\"
        );
    }

    #[test]
    fn a_sequence_the_history_cuts_off_survives() {
        passes(b"text\x1b[38;2;1");
        passes(b"text\x1b]0;half a ti");
        passes(b"text\x1b");
    }

    #[test]
    fn an_abandoned_sequence_does_not_swallow_the_next() {
        assert_eq!(filtered(b"\x1b[3\x1b[31mred"), b"\x1b[3\x1b[31mred");
        assert_eq!(filtered(b"\x1b]0;t\x1b[31mred"), b"\x1b]0;t\x1b[31mred");
        assert_eq!(filtered(b"\x1b]0;t\x1b[cred"), b"\x1b]0;tred");
    }
}
