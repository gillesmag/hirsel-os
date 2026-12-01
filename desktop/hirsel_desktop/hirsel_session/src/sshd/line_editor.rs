pub(super) struct LineEditor {
    pub(super) buf: Vec<char>,
    pub(super) cursor: usize,
    history: Vec<String>,
    hist_idx: Option<usize>,
    esc_state: EscState,
    pub(super) pty: bool,
    pub(super) repl_active: bool,
    pub(super) paste_active: bool,
    last_was_cr: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EscState {
    Normal,
    Esc,
    Csi,
    Ss3,
}

pub(super) enum LineAction {
    Submit(String),
    ClearScreen,
    Disconnect,
    TabComplete,
}

impl LineEditor {
    pub(super) fn new(pty: bool) -> Self {
        Self {
            buf: Vec::new(),
            cursor: 0,
            history: Vec::new(),
            hist_idx: None,
            esc_state: EscState::Normal,
            pty,
            repl_active: false,
            paste_active: false,
            last_was_cr: false,
        }
    }

    pub(super) fn prompt_str(&self) -> &'static str {
        if !self.pty {
            return "";
        }
        if self.paste_active {
            "\x1b[1;33mpaste │ \x1b[0m"
        } else if self.repl_active {
            "\x1b[1;36mhirsel-repl › \x1b[0m"
        } else {
            "\x1b[1;32mhirsel-sh › \x1b[0m"
        }
    }

    pub(super) fn render_line(&self, out: &mut Vec<u8>) {
        if !self.pty {
            return;
        }
        out.extend_from_slice(b"\r\x1b[2K");
        out.extend_from_slice(self.prompt_str().as_bytes());
        let text: String = self.buf.iter().collect();
        out.extend_from_slice(text.as_bytes());
        let tail = self.buf.len().saturating_sub(self.cursor);
        if tail > 0 {
            out.extend_from_slice(format!("\x1b[{tail}D").as_bytes());
        }
    }

    pub(super) fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Vec<LineAction> {
        let mut actions = Vec::new();
        let text = String::from_utf8_lossy(bytes);
        for ch in text.chars() {
            match self.esc_state {
                EscState::Esc => {
                    match ch {
                        '[' => self.esc_state = EscState::Csi,
                        'O' => self.esc_state = EscState::Ss3,
                        _ => self.esc_state = EscState::Normal,
                    }
                    continue;
                }
                EscState::Csi => {
                    if ch.is_ascii_digit() || ch == ';' {
                        // Track CSI parameter (e.g. ESC [ 3 ~ for Delete)
                        if ch == '3' {
                            // Delete key follows with '~'
                            if self.cursor < self.buf.len() {
                                self.buf.remove(self.cursor);
                                self.render_line(out);
                            }
                        }
                        continue;
                    }
                    self.esc_state = EscState::Normal;
                    match ch {
                        'A' => self.history_prev(out),
                        'B' => self.history_next(out),
                        'C' => {
                            if self.cursor < self.buf.len() {
                                self.cursor += 1;
                                self.render_line(out);
                            }
                        }
                        'D' => {
                            if self.cursor > 0 {
                                self.cursor -= 1;
                                self.render_line(out);
                            }
                        }
                        'H' => {
                            self.cursor = 0;
                            self.render_line(out);
                        }
                        'F' => {
                            self.cursor = self.buf.len();
                            self.render_line(out);
                        }
                        _ => {}
                    }
                    continue;
                }
                EscState::Ss3 => {
                    self.esc_state = EscState::Normal;
                    match ch {
                        'H' => {
                            self.cursor = 0;
                            self.render_line(out);
                        }
                        'F' => {
                            self.cursor = self.buf.len();
                            self.render_line(out);
                        }
                        _ => {}
                    }
                    continue;
                }
                EscState::Normal => {}
            }

            match ch {
                '\x1b' => {
                    self.last_was_cr = false;
                    self.esc_state = EscState::Esc;
                }
                '\r' | '\n' => {
                    if ch == '\n' && self.last_was_cr {
                        self.last_was_cr = false;
                        continue;
                    }
                    self.last_was_cr = ch == '\r';
                    if self.pty {
                        out.extend_from_slice(b"\r\n");
                    }
                    let line: String = self.buf.drain(..).collect();
                    self.cursor = 0;
                    self.hist_idx = None;
                    if self.paste_active {
                        actions.push(LineAction::Submit(line));
                    } else {
                        let trimmed = line.trim().to_string();
                        if !trimmed.is_empty() && self.history.last() != Some(&trimmed) {
                            self.history.push(trimmed.clone());
                            if self.history.len() > 200 {
                                self.history.remove(0);
                            }
                        }
                        actions.push(LineAction::Submit(trimmed));
                    }
                }
                '\x03' => {
                    self.last_was_cr = false;
                    // Ctrl-C: cancel paste mode, cancel line, or exit REPL if active & empty
                    if self.pty {
                        out.extend_from_slice(b"^C\r\n");
                    }
                    let was_empty = self.buf.is_empty();
                    self.buf.clear();
                    self.cursor = 0;
                    self.hist_idx = None;
                    if self.paste_active {
                        actions.push(LineAction::Submit(":cancel".to_string()));
                    } else if was_empty && self.repl_active {
                        actions.push(LineAction::Submit(":exit".to_string()));
                    } else {
                        self.render_line(out);
                    }
                }
                '\x04' => {
                    self.last_was_cr = false;
                    // Ctrl-D: finish `:paste`, exit REPL, or disconnect on empty line
                    if self.paste_active {
                        if !self.buf.is_empty() {
                            let line: String = self.buf.drain(..).collect();
                            self.cursor = 0;
                            actions.push(LineAction::Submit(line));
                        }
                        if self.pty {
                            out.extend_from_slice(b"\r\n");
                        }
                        actions.push(LineAction::Submit(":end".to_string()));
                    } else if self.buf.is_empty() {
                        if self.repl_active {
                            if self.pty {
                                out.extend_from_slice(b"\r\n");
                            }
                            actions.push(LineAction::Submit(":exit".to_string()));
                        } else {
                            actions.push(LineAction::Disconnect);
                        }
                    } else if self.cursor < self.buf.len() {
                        self.buf.remove(self.cursor);
                        self.render_line(out);
                    }
                }
                '\x7f' | '\x08' => {
                    if self.cursor > 0 {
                        self.cursor -= 1;
                        self.buf.remove(self.cursor);
                        self.render_line(out);
                    }
                }
                '\x01' => {
                    // Ctrl-A
                    self.cursor = 0;
                    self.render_line(out);
                }
                '\x05' => {
                    // Ctrl-E
                    self.cursor = self.buf.len();
                    self.render_line(out);
                }
                '\x15' => {
                    // Ctrl-U: kill to start
                    self.buf.drain(0..self.cursor);
                    self.cursor = 0;
                    self.render_line(out);
                }
                '\x0b' => {
                    // Ctrl-K: kill to end
                    self.buf.truncate(self.cursor);
                    self.render_line(out);
                }
                '\x17' => {
                    // Ctrl-W: delete previous word
                    while self.cursor > 0 && self.buf[self.cursor - 1] == ' ' {
                        self.cursor -= 1;
                        self.buf.remove(self.cursor);
                    }
                    while self.cursor > 0 && self.buf[self.cursor - 1] != ' ' {
                        self.cursor -= 1;
                        self.buf.remove(self.cursor);
                    }
                    self.render_line(out);
                }
                '\x0c' => {
                    // Ctrl-L: clear screen
                    actions.push(LineAction::ClearScreen);
                }
                '\t' => {
                    self.last_was_cr = false;
                    if self.paste_active {
                        for _ in 0..4 {
                            self.buf.insert(self.cursor, ' ');
                            self.cursor += 1;
                        }
                        self.render_line(out);
                    } else {
                        actions.push(LineAction::TabComplete);
                    }
                }
                c if !c.is_control() => {
                    self.last_was_cr = false;
                    self.buf.insert(self.cursor, c);
                    self.cursor += 1;
                    self.render_line(out);
                }
                _ => {}
            }
        }
        actions
    }

    pub(super) fn history_prev(&mut self, out: &mut Vec<u8>) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.hist_idx {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.hist_idx = Some(next);
        self.buf = self.history[next].chars().collect();
        self.cursor = self.buf.len();
        self.render_line(out);
    }

    pub(super) fn history_next(&mut self, out: &mut Vec<u8>) {
        let Some(idx) = self.hist_idx else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.hist_idx = None;
            self.buf.clear();
            self.cursor = 0;
        } else {
            let next = idx + 1;
            self.hist_idx = Some(next);
            self.buf = self.history[next].chars().collect();
            self.cursor = self.buf.len();
        }
        self.render_line(out);
    }
}

pub(super) fn format_ssh_output(text: &str, pty: bool) -> String {
    if pty {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

// ── Public Server Entrypoint ─────────────────────────────────────────────────

