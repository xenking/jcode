use super::super::{
    ShellSearch, codemode_ledger, decimal, diagnostics, numbered_match, routine_line,
};
use super::{Pool, ToolOutput, Value};
use std::{collections::BTreeMap, ops::Range};

impl Pool<'_> {
    pub(super) fn agentgrep(&mut self, input: &Value) -> Option<()> {
        if input.get("paths_only").and_then(Value::as_bool) == Some(true) {
            self.shown_limit = 8;
            self.label = "paths";
            for row in 0..self.lines.len() {
                let text = self.line(row);
                if text.is_empty() || text.starts_with(char::is_whitespace) {
                    return None;
                }
                self.push(row, None, None, Vec::new());
            }
            return Some(());
        }
        if self.lines.len() < 2 || !self.line(0).starts_with("query: ") {
            return None;
        }
        match input.get("mode").and_then(Value::as_str).unwrap_or("grep") {
            "find" => return self.find(),
            "grep" => {}
            _ => return None,
        }
        let (matches, _) = self.line(1).strip_prefix("matches: ")?.split_once(" in ")?;
        let Ok(total_matches) = matches.parse::<usize>() else {
            return None;
        };
        self.mandatory.extend([0, 1]);
        let mut file = None;
        let mut symbols = None;
        let mut group = None;
        for row in 2..self.lines.len() {
            let line = self.line(row);
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("      - @ ") {
                let (number, content) = rest.split_once(' ')?;
                let content_offset = line.len() - content.len();
                if !decimal(number) {
                    return None;
                }
                let Ok(number @ 1..) = number.parse::<usize>() else {
                    return None;
                };
                let file = file?;
                let mut headers = vec![file];
                headers.extend(symbols);
                headers.extend(group);
                self.source_incomplete |= line.contains(" [truncated: ");
                self.push(row, Some(number), Some(file), headers);
                self.candidates.last_mut()?.content_offset = content_offset;
            } else if line.starts_with("    - ... ") || line.starts_with("... ") {
                let local = line.starts_with("    ");
                self.source_incomplete = true;
                self.mandatory.push(row);
                if local {
                    self.mandatory.push(file?);
                }
            } else if line.starts_with("    - other: ") {
                // Inventory of symbols outside the match groups.
            } else if line.starts_with("    - ") && file.is_some() {
                group = Some(row);
            } else if line.starts_with("  symbols: ") && file.is_some() && group.is_none() {
                symbols = Some(row);
            } else if !line.starts_with(char::is_whitespace) {
                file = Some(row);
                symbols = None;
                group = None;
            } else {
                return None;
            }
        }
        self.source_incomplete |= self.candidates.len() != total_matches;
        Some(())
    }

    fn find(&mut self) -> Option<()> {
        let Ok(total) = self.line(1).strip_prefix("top files: ")?.parse::<usize>() else {
            return None;
        };
        self.shown_limit = 6;
        self.label = "files";
        self.mandatory.extend([0, 1]);
        let mut file = 0;
        for row in 2..self.lines.len() {
            let line = self.line(row);
            if line.is_empty() {
                continue;
            }
            if !line.starts_with(char::is_whitespace) {
                let (number, _) = line.split_once(". ")?;
                file += 1;
                if number.parse::<usize>() != Ok(file) {
                    return None;
                }
                self.push(row, None, None, Vec::new());
            } else {
                self.candidates.last_mut()?.end = row + 1;
            }
        }
        (file == total).then_some(())
    }

    pub(super) fn bash(&mut self, input: &Value, stock_body: &str) -> Option<()> {
        let command = input.get("command")?.as_str()?;
        if let Some(search) = ShellSearch::from_command(command) {
            return self.shell_search(search, stock_body);
        }
        self.status = stock_status(stock_body, "Shell exit code: ");
        self.label = "routine build and passing test lines";
        self.diagnostic_rows(0..self.lines.len());
        Some(())
    }

    fn shell_search(&mut self, search: ShellSearch, stock_body: &str) -> Option<()> {
        self.label = match search {
            ShellSearch::Paths => "paths",
            ShellSearch::Matches => "matching lines",
        };
        self.shown_limit = 8;
        let has_original_exit =
            (0..self.lines.len()).any(|row| self.line(row).starts_with("Exit code: "));
        if !has_original_exit {
            self.status = stock_status(stock_body, "Shell exit code: ");
        }
        let numbered =
            matches!(search, ShellSearch::Matches) && numbered_match(self.line(0)).is_some();
        if numbered {
            const MISSING_FILENAMES: &str = "[Context selection: the output omitted filenames. See the search command for input paths.]";
            if let Some(status) = &mut self.status {
                status.push('\n');
                status.push_str(MISSING_FILENAMES);
            } else {
                self.status = Some(MISSING_FILENAMES.to_owned());
            }
        }
        let mut paths = BTreeMap::new();
        for row in 0..self.lines.len() {
            let line = self.line(row);
            if line.is_empty() {
                continue;
            }
            if line.starts_with("Exit code: ") || line.starts_with("Tip: use `agentgrep`") {
                self.mandatory.push(row);
                continue;
            }
            let (file_line, group, content_offset) = match search {
                ShellSearch::Paths => (None, None, 0),
                ShellSearch::Matches => {
                    let (numbered_line, group) = if numbered {
                        (line, 0)
                    } else {
                        let (path, numbered_line) = line.split_once(':')?;
                        let group = *paths.entry(path.to_owned()).or_insert(row);
                        (numbered_line, group)
                    };
                    numbered_match(numbered_line)?;
                    let (number, content) = numbered_line.split_once(':')?;
                    let Ok(number) = number.parse() else {
                        return None;
                    };
                    (Some(number), Some(group), line.len() - content.len())
                }
            };
            self.push(row, file_line, None, Vec::new());
            let candidate = self.candidates.last_mut()?;
            candidate.diversity_group = group;
            candidate.content_offset = content_offset;
        }
        self.source_incomplete = matches!(search, ShellSearch::Matches);
        Some(())
    }

    pub(super) fn background(
        &mut self,
        input: &Value,
        output: &ToolOutput,
        stock_body: &str,
    ) -> Option<()> {
        self.label = "routine build and passing test lines";
        let end = self.lines.len();
        match input.get("action")?.as_str()? {
            "list" => return self.background_list(output),
            "output" => self.diagnostic_rows(0..end),
            "wait" => {
                let marker = (0..end.saturating_sub(2)).find(|&row| {
                    self.line(row) == "Output preview:" && self.line(row + 1) == "```text"
                })?;
                if self.line(end - 1) != "```" {
                    return None;
                }
                self.mandatory.extend(0..marker + 2);
                self.mandatory.push(end - 1);
                self.diagnostic_rows(marker + 2..end - 1);
            }
            _ => return None,
        }
        self.status = stock_status(stock_body, "Exit code: ");
        Some(())
    }

    fn background_list(&mut self, output: &ToolOutput) -> Option<()> {
        let tasks = output.metadata.as_ref()?.get("tasks")?.as_array()?;
        let end = 4 + tasks.len();
        if end > self.lines.len() {
            return None;
        }
        self.label = "background task entries eligible for selection";
        self.mandatory.extend(0..4);
        self.mandatory.extend(end..self.lines.len());
        for (row, task) in (4..end).zip(tasks) {
            if task.get("status")?.as_str()? == "running" {
                self.mandatory.push(row);
            } else {
                self.push(row, None, None, Vec::new());
            }
        }
        Some(())
    }

    pub(super) fn batch(&mut self, input: &Value) -> Option<()> {
        let calls = input.get("tool_calls")?.as_array()?;
        let sections = calls.len();
        let end = self.lines.len().checked_sub(1)?;
        let mut start = 0;
        self.label = "routine build and passing test lines across subtasks";
        for index in 1..=sections {
            if self.line(start) != format!("--- [{index}] bash ---") {
                return None;
            }
            self.mandatory.push(start);
            let next = format!("--- [{}] bash ---", index + 1);
            let section_end = if index == sections {
                end
            } else {
                (start + 1..end)
                    .find(|&row| self.line(row) == next && self.line(row - 1).is_empty())?
            };
            // Match P0 per-section eligibility. Complete only its recognized subresults.
            let range = start + 1..section_end;
            let section = self
                .text
                .get(self.lines.get(start + 1)?.start..self.lines.get(section_end)?.start)?;
            if diagnostics(section, false).is_some() {
                self.diagnostic_rows(range);
            } else {
                self.mandatory.extend(range);
            }
            start = section_end;
        }
        self.mandatory.push(end);
        Some(())
    }

    pub(super) fn codemode(&mut self, output: &ToolOutput) -> Option<()> {
        let summary = codemode_ledger::output_summary("codemode", output)?;
        let original_body = output.output.get(..summary.report_body_bytes?)?;
        // The ledger boundary must separate complete original lines.
        let end = original_body.lines().count();
        let footer_start = self.lines.get(end)?.start;
        let clean_body = crate::message::strip_ansi_escape_sequences(original_body);
        if !(self
            .text
            .get(..footer_start)?
            .trim_end_matches(['\r', '\n'])
            == clean_body.trim_end_matches(['\r', '\n']))
        {
            return None;
        }
        self.label = "routine build and passing test lines";
        self.mandatory.push(0);
        let log_end = if self.line(0) == "console:" {
            (1..end)
                .find(|&row| {
                    self.line(row - 1).is_empty()
                        && matches!(self.line(row), "result:" | "result: undefined")
                })
                .unwrap_or(end)
        } else {
            end
        };
        self.mandatory.extend(log_end..self.lines.len());
        self.diagnostic_rows(1..log_end);
        Some(())
    }

    fn diagnostic_rows(&mut self, range: Range<usize>) {
        for row in range {
            let line = self.line(row);
            if routine_line(line).is_some() {
                self.push(row, None, None, Vec::new());
            } else if !line.is_empty() {
                self.mandatory.push(row);
            }
        }
    }
}

fn stock_status(stock_body: &str, prefix: &str) -> Option<String> {
    let line = stock_body.lines().next()?;
    let Ok(exit) = line.strip_prefix(prefix)?.parse::<i64>() else {
        return None;
    };
    Some(format!("[Context selection: {prefix}{exit}.]"))
}
