//! The question sheet temporarily borrows the composer; attachments stay with the draft.
use super::*;
use frabhand::agent::questions::Pending;

pub(super) struct QueuedAnswer {
    pub(super) summary: String,
    cards: Vec<Card>,
    request: Pending,
    values: Vec<String>,
}

// One scrollback block keeps each question next to its own answer when the
// viewport clips the top of a message. Queued previews reuse the same layout.
pub(super) struct Card {
    number: usize,
    total: usize,
    title: String,
    answer: Option<user_message::Message>,
}

impl Card {
    fn group(titles: &[&str], answers: &[&str]) -> Vec<Self> {
        titles
            .iter()
            .enumerate()
            .map(|(index, title)| Self {
                number: index + 1,
                total: titles.len(),
                title: clean(title),
                answer: answers
                    .get(index)
                    .map(|s| user_message::Message::new(ansi::user(s))),
            })
            .collect()
    }

    pub(super) fn rows(&self, ui: Language, cols: usize, limit: usize) -> Vec<(String, Tone)> {
        let mut answer = match &self.answer {
            Some(message) => message.box_rows(cols, limit, true),
            None => gutter(ui.label("Question skipped"), &Tone::Info, cols, limit),
        };
        if answer.len() >= limit {
            return answer;
        }
        let title = format!(
            "{} {}/{}\n{}",
            ui.label("Question"),
            self.number,
            self.total,
            self.title
        );
        let mut rows = gutter(&title, &Tone::Question, cols, limit - answer.len());
        rows.append(&mut answer);
        rows
    }

    #[cfg(test)]
    pub(super) fn text(&self) -> String {
        format!(
            "{}\n{}",
            self.title,
            self.answer.as_ref().map_or("", |m| m.text())
        )
    }
}

impl QueuedAnswer {
    // Reserve the activity label and withdrawal hint. Never show half a box.
    pub(super) fn rows(
        &self,
        ui: Language,
        cols: usize,
        room: usize,
    ) -> Option<Vec<(String, Tone)>> {
        let mut rows = Vec::new();
        for card in &self.cards {
            rows.extend(card.rows(ui, cols, room - rows.len() + 1));
            if rows.len() > room {
                return None;
            }
        }
        Some(rows)
    }
}

#[derive(Default)]
pub(super) struct Questions {
    pending: VecDeque<Pending>,
    draft: Option<Composer>,
    sheets: std::collections::HashMap<String, Sheet>,
    dismissed: Option<String>,
    pub(super) hits: Vec<(usize, usize, usize)>,
    // A blocking answer can be accepted before the tool checkpoint reaches the UI.
    submitted: Option<(String, String)>,
}

// Keep the input histories separate, including when a different request becomes blocking.
#[derive(Default)]
struct Sheet {
    index: usize,
    fields: [Field; 3],
    recalled: bool,
}

#[derive(Default)]
struct Field {
    input: Composer,
    menu: usize,
    chosen: bool,
}

impl Field {
    fn value(&self, options: &[String]) -> String {
        let text = self.input.text();
        if text.trim().is_empty() && self.chosen {
            return options.get(self.menu).cloned().unwrap_or_default();
        }
        text.trim().to_owned()
    }
}

fn preview(answers: &[String]) -> String {
    clean(&answers.join(" · ")).replace('\n', " ")
}

// Sessions store asynchronous answers as a plain user message. Match an
// actual pending tool result, never just a user-typed "Reply to ..." prefix.
#[derive(Default)]
pub(super) struct FollowUps {
    pending: std::collections::HashMap<String, Vec<String>>,
    checked_prefix: bool,
}

fn titles(args: &Value) -> Option<Vec<&str>> {
    let questions = args["questions"].as_array()?;
    if !(1..=3).contains(&questions.len()) {
        return None;
    }
    questions.iter().map(|q| q["title"].as_str()).collect()
}

fn reply_parts(text: &str) -> Option<(&str, &str)> {
    text.strip_prefix("Reply to ")?.split_once(":\n")
}

impl FollowUps {
    pub(super) fn remember(&mut self, data: &Value, args: &Value) {
        if data["status"] == "pending"
            && let Some(id) = data["request_id"].as_str()
            && let Some(titles) = titles(args)
        {
            self.pending.insert(
                id.to_owned(),
                titles.into_iter().map(str::to_owned).collect(),
            );
        }
    }

    pub(super) fn consume(&mut self, text: &str) {
        if let Some((id, _)) = reply_parts(text) {
            self.pending.remove(id);
        }
    }

    pub(super) fn display(&mut self, view: &mut View, text: &str) -> Option<()> {
        let (id, mut body) = reply_parts(text)?;
        if !self.checked_prefix
            && !self.pending.contains_key(id)
            && id.len() == 12
            && id.bytes().all(|c| c.is_ascii_hexdigit())
            && let Some(earlier) = &view.earlier
        {
            self.checked_prefix = true;
            let mut older = Self::default();
            earlier.collect_questions(&mut older);
            self.pending.extend(older.pending);
        }
        let titles: Vec<_> = self.pending.get(id)?.iter().map(String::as_str).collect();
        let mut answers = Vec::new();
        if body != "Skipped." {
            for (i, title) in titles.iter().enumerate() {
                body = body.strip_prefix(*title)?.strip_prefix('\n')?;
                let answer = if let Some(next) = titles.get(i + 1) {
                    let delimiter = format!("\n{next}\n");
                    let (answer, rest) = body.split_once(&delimiter)?;
                    // A multiline answer can itself contain the next question.
                    if rest.contains(&delimiter) {
                        return None;
                    }
                    body = &body[answer.len() + 1..];
                    answer
                } else {
                    body
                };
                if answer.trim().is_empty() {
                    return None;
                }
                answers.push(answer);
            }
        }
        view.display_cards(Card::group(&titles, &answers));
        self.pending.remove(id);
        Some(())
    }
}

impl View {
    fn submit_question(
        &mut self,
        request: Pending,
        answers: Option<Vec<String>>,
    ) -> Result<Option<Queued>> {
        let summary = answers
            .as_deref()
            .map(preview)
            .unwrap_or_else(|| self.language.label("Question skipped").to_owned());
        let id = request.id.clone();
        let Some((request, prompt)) = request.submit(answers.as_deref())? else {
            self.questions.submitted = Some((id, summary));
            return Ok(None);
        };
        let titles: Vec<_> = request.questions.iter().map(|q| q.title.as_str()).collect();
        let values = answers.unwrap_or_default();
        let cards = Card::group(
            &titles,
            &values.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        Ok(Some(Queued {
            route: None,
            draft: prompt.clone(),
            prompt,
            answer: Some(QueuedAnswer {
                summary,
                request,
                values,
                cards,
            }),
        }))
    }

    pub(super) fn recall_answer(&mut self, queued: &mut VecDeque<Queued>) -> bool {
        if self.answering() || self.modal.is_some() {
            return false;
        }
        // Remove it before borrowing the composer: the current turn may finish during editing.
        let Some(answer) = queued.back_mut().and_then(|item| item.answer.take()) else {
            return false;
        };
        queued.pop_back();
        let mut sheet = Sheet {
            recalled: true,
            ..Sheet::default()
        };
        for ((field, q), value) in sheet
            .fields
            .iter_mut()
            .zip(&answer.request.questions)
            .zip(answer.values)
        {
            field.input.set(&value);
            field.menu = q
                .options
                .iter()
                .position(|v| *v == value)
                .unwrap_or(q.options.len());
        }
        self.questions
            .sheets
            .insert(answer.request.id.clone(), sheet);
        self.questions.pending.push_front(answer.request);
        self.open_question();
        true
    }

    pub(super) fn submitted_answer(&self) -> Option<&str> {
        self.questions
            .submitted
            .as_ref()
            .map(|(_, answer)| answer.as_str())
    }

    fn display_cards(&mut self, cards: Vec<Card>) {
        self.gap(self.in_reply());
        for card in cards {
            self.push(Scrollback::Question(card));
        }
    }

    pub(super) fn display_queued(&mut self, queued: Queued) -> String {
        let mut draft = Composer::default();
        draft.set(&queued.draft);
        self.sending = Some(draft);
        if let Some(reply) = queued.answer {
            self.display_cards(reply.cards);
        } else {
            self.user(&queued.draft);
        }
        queued.prompt
    }

    pub(super) fn question_receipt(
        &mut self,
        result: &str,
        args: &Value,
        replay: Option<&mut FollowUps>,
    ) {
        self.mark_intermediate();
        let data = serde_json::from_str::<Value>(result).unwrap_or_default();
        if replay.is_none()
            && self
                .questions
                .submitted
                .as_ref()
                .is_some_and(|(id, _)| data["request_id"] == *id)
        {
            self.questions.submitted = None;
        }
        match data["status"].as_str() {
            Some("not_pending") => (),
            Some("pending") => {
                if let Some(history) = replay {
                    history.remember(&data, args);
                }
            }
            Some("skipped") => {
                if let Some(titles) = titles(args) {
                    self.display_cards(Card::group(&titles, &[]));
                } else {
                    self.styled(self.language.label("Question skipped"), Tone::Info);
                }
            }
            Some("answered") => {
                let (titles, values): (Vec<_>, Vec<_>) = data["answers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some((p["question"].as_str()?, p["answer"].as_str()?)))
                    .unzip();
                if titles.is_empty() {
                    self.styled(self.language.label("Invalid question"), Tone::Info);
                } else {
                    self.display_cards(Card::group(&titles, &values));
                }
            }
            _ => self.styled(self.language.label("Invalid question"), Tone::Info),
        }
    }

    pub(super) fn receive_questions(&mut self, job: &mut Active) {
        while let Ok(question) = job.questions.try_recv() {
            self.receive_question(question);
        }
    }

    fn receive_question(&mut self, question: Pending) {
        if question.cancelled() {
            return;
        }
        let pending = &mut self.questions.pending;
        if question.questions.is_empty() {
            let pos = pending.iter().position(|q| q.id == question.id);
            question.attach_wait(pos.and_then(|i| pending.get_mut(i)));
            let Some(pos) = pos else {
                return;
            };
            if self.questions.dismissed.as_ref() == Some(&pending[pos].id) {
                self.questions.dismissed = None;
            }
            // Never steal keystrokes from an open group, but put the wait next in line.
            let next = usize::from(self.questions.draft.is_some());
            if pos > next {
                let request = pending.remove(pos).unwrap();
                pending.insert(next, request);
            }
        } else if question.blocking() {
            let pos = usize::from(self.questions.draft.is_some());
            pending.insert(pos, question);
        } else {
            pending.push_back(question);
        }
        self.dirty = true;
    }

    fn save_field(&mut self) {
        let id = &self.questions.pending.front().unwrap().id;
        let sheet = self.questions.sheets.get_mut(id).unwrap();
        let field = &mut sheet.fields[sheet.index];
        field.input = std::mem::take(&mut self.input);
        field.menu = self.menu_index;
    }

    pub(super) fn expire_untouched(&mut self) {
        let active = self.answering();
        if active {
            self.save_field();
        }
        let front = self.questions.pending.front().map(|q| q.id.clone());
        let state = &mut self.questions;
        state.pending.retain(|q| {
            let keep = q.blocking()
                || state.sheets.get(&q.id).is_some_and(|sheet| {
                    sheet.recalled
                        || sheet
                            .fields
                            .iter()
                            .zip(&q.questions)
                            .any(|(field, item)| !field.value(&item.options).is_empty())
                });
            if !keep {
                state.sheets.remove(&q.id);
            }
            keep
        });
        if active {
            if self.questions.pending.front().map(|q| &q.id) == front.as_ref() {
                self.open_question();
            } else {
                self.close_question();
            }
        }
    }

    fn close_question(&mut self) {
        if let Some(draft) = self.questions.draft.take() {
            self.input = draft;
            self.modal = None;
            self.menu_index = 0;
            self.dirty = true;
        }
    }
    pub(super) fn clear_questions(&mut self) {
        self.close_question();
        self.questions = Questions::default();
    }
    pub(super) fn blocked_on_question(&self) -> bool {
        self.questions
            .pending
            .iter()
            .any(|q| q.blocking() && !q.cancelled())
    }
    pub(super) fn question_hint(&self) -> Option<&'static str> {
        self.questions.pending.front().map(|q| {
            if q.blocking() {
                "Alt+Q · Waiting for your answer"
            } else {
                "Alt+Q · Question pending"
            }
        })
    }
    pub(super) fn show_new_question(&mut self) {
        if !self.answering()
            && self.modal.is_none()
            && let Some(request) = self.questions.pending.front()
            && self.questions.dismissed.as_ref() != Some(&request.id)
        {
            self.open_question();
        }
    }
    fn open_question(&mut self) {
        let Some(request) = self.questions.pending.front() else {
            self.status("No pending questions");
            return;
        };
        if self.questions.draft.is_none() {
            self.questions.draft = Some(std::mem::take(&mut self.input));
        }
        let sheet = self.questions.sheets.entry(request.id.clone()).or_default();
        let index = sheet.index;
        let q = &request.questions[index];
        let field = &mut sheet.fields[index];
        self.input = std::mem::take(&mut field.input);
        self.menu_index = field.menu;
        let answers = sheet
            .fields
            .iter()
            .zip(&request.questions)
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(_, (field, item))| field.value(&item.options))
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        let mut panel = picker_panel::Panel::question(
            format!(
                "Question {}/{} · {}",
                index + 1,
                request.questions.len(),
                q.title
            ),
            &q.options,
            &answers,
        );
        panel.answer_hints(sheet.recalled, request.questions.len() > 1);
        self.questions.hits.clear();
        self.modal = Some(panel);
        self.dirty = true;
    }
    pub(super) fn answering(&self) -> bool {
        self.questions.draft.is_some()
    }
    pub(super) fn question_click(&mut self, event: event::MouseEvent) -> bool {
        if !self.answering() || event.kind != event::MouseEventKind::Down(event::MouseButton::Left)
        {
            return false;
        }
        let Some(&(_, option, _)) = self.questions.hits.iter().find(|&&(y, _, right)| {
            usize::from(event.row) == y && usize::from(event.column) < right
        }) else {
            return false;
        };
        let request = &self.questions.pending[0];
        let sheet = self.questions.sheets.get_mut(&request.id).unwrap();
        let len = request.questions[sheet.index].options.len();
        self.dirty = true;
        self.menu_index = option;
        if option >= len {
            return false;
        }
        self.input.set("");
        sheet.fields[sheet.index].chosen = true;
        true
    }
    pub(super) fn answer_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Result<Option<Queued>> {
        if !self.answering() {
            self.open_question();
            return Ok(None);
        }
        let request = self.questions.pending.front().unwrap();
        let id = request.id.clone();
        let count = request.questions.len();
        let sheet = self.questions.sheets.get_mut(&id).unwrap();
        let index = sheet.index;
        let q = &request.questions[index];
        let n = q.options.len();
        self.dirty = true;
        let digit = match code {
            KeyCode::Char(c @ '1'..='6')
                if modifiers.is_empty() && self.input.chars.is_empty() && self.menu_index < n =>
            {
                Some((c as u8 - b'1') as usize)
            }
            _ => None,
        };
        let code = if let Some(choice) = digit.filter(|&i| i < n) {
            sheet.fields[index].chosen = true;
            self.menu_index = choice;
            KeyCode::Enter
        } else {
            code
        };
        let arrow = matches!(code, KeyCode::Left | KeyCode::Right)
            && modifiers.is_empty()
            && (self.input.chars.is_empty()
                || self.menu_index < n && q.options[self.menu_index] == self.input.text());
        if count > 1 && (arrow || matches!(code, KeyCode::Tab | KeyCode::BackTab)) {
            let back = matches!(code, KeyCode::Left | KeyCode::BackTab)
                || modifiers.contains(KeyModifiers::SHIFT);
            self.save_field();
            self.questions.sheets.get_mut(&id).unwrap().index =
                (index + if back { count - 1 } else { 1 }) % count;
            self.open_question();
            return Ok(None);
        }
        match code {
            KeyCode::Esc | KeyCode::F(2) => {
                if code == KeyCode::Esc && sheet.recalled && !request.blocking() {
                    self.questions.pending.pop_front();
                    self.questions.sheets.remove(&id);
                } else {
                    self.questions.dismissed = Some(id);
                    self.save_field();
                }
                self.close_question();
                // An unrelated, hidden draft must not strand a model waiting on another group.
                let pending = &mut self.questions.pending;
                if pending.get(1).is_some_and(Pending::blocking) && !pending[0].blocking() {
                    pending.swap(0, 1);
                }
            }
            KeyCode::Up | KeyCode::Down => {
                let old = self.menu_index;
                self.menu_index = if code == KeyCode::Up {
                    old.saturating_sub(1)
                } else {
                    (old + 1).min(n)
                };
                sheet.fields[index].chosen = self.menu_index < n;
                if sheet.recalled && old != self.menu_index {
                    self.input
                        .set(q.options.get(self.menu_index).map_or("", String::as_str));
                }
            }
            KeyCode::Char(c) if modifiers.contains(KeyModifiers::CONTROL) => match c {
                'u' => {
                    self.input.kill_line(true);
                    self.menu_index = n;
                }
                'k' => {
                    self.input.kill_line(false);
                    self.menu_index = n;
                }
                'a' => {
                    self.input.edit(KeyCode::Home);
                }
                'e' => {
                    self.input.edit(KeyCode::End);
                }
                'w' => {
                    self.input.word(false, true, false);
                    self.menu_index = n;
                }
                'j' => {
                    self.input.insert(['\n']);
                    self.menu_index = n;
                }
                _ => (),
            },
            KeyCode::Enter | KeyCode::F(3) => {
                let skip = code == KeyCode::F(3);
                let answers = if skip {
                    None
                } else {
                    if !sheet.fields[index].chosen && self.input.chars.is_empty() {
                        return Ok(None);
                    }
                    sheet.fields[index].chosen = self.menu_index < n;
                    self.save_field();
                    let sheet = self.questions.sheets.get_mut(&id).unwrap();
                    let answers: Vec<_> = sheet
                        .fields
                        .iter()
                        .zip(&self.questions.pending[0].questions)
                        .map(|(field, item)| field.value(&item.options))
                        .collect();
                    let next = if answers[index].is_empty() {
                        Some(index)
                    } else if index + 1 < count {
                        Some(index + 1)
                    } else {
                        answers.iter().position(String::is_empty)
                    };
                    if let Some(next) = next {
                        sheet.index = next;
                        self.open_question();
                        return Ok(None);
                    }
                    Some(answers)
                };
                self.questions.sheets.remove(&id);
                let request = self.questions.pending.pop_front().unwrap();
                self.close_question();
                return self.submit_question(request, answers);
            }
            KeyCode::Char(c)
                if !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.menu_index = n;
                self.input.insert([c]);
            }
            _ => {
                if self.input.edit(code) && matches!(code, KeyCode::Backspace | KeyCode::Delete) {
                    self.menu_index = n;
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{render::Activity, tests::model_agent};
    use frabhand::agent::questions::Question;

    fn color() -> Question {
        Question {
            title: "Color?".into(),
            options: vec!["빨강".into(), "파랑".into()],
        }
    }

    fn label() -> Question {
        Question {
            title: "Label?".into(),
            options: vec![],
        }
    }

    fn queued(view: &mut View, questions: Vec<Question>, values: &[&str]) -> VecDeque<Queued> {
        let request = Pending::new("abc".into(), questions, None);
        let answers = Some(values.iter().map(|s| s.to_string()).collect());
        VecDeque::from([view.submit_question(request, answers).unwrap().unwrap()])
    }

    #[test]
    fn previous_answers_stay_in_the_sheet_without_becoming_choices() {
        let answers = ["파랑".into(), "직접\n입력".into()];
        let panel =
            picker_panel::Panel::question("Question 3/3".into(), &["다음".into()], &answers);
        let rows = panel.rows(40, 14, 0, Language::Korean);
        assert!(rows.iter().any(|row| row.contains("✓ 파랑")));
        assert!(rows.iter().any(|row| row.contains("✓ 직접 입력")));
        assert!(rows.iter().any(|row| row.contains("❯ 다음")));
        assert_eq!(panel.options.len(), 2);
    }

    #[test]
    fn queued_preview_shows_answers_but_delivery_and_recall_keep_the_request_id() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        let prompt = "Reply to abc:\nColor?\n파랑\nLabel?\n내 답";
        let mut queue = queued(&mut view, vec![color(), label()], &["파랑", "내 답"]);
        let reply = queue.back().unwrap();
        let mut preview = view.activity(40, 24, &queue);
        assert!(matches!(preview.pop(), Some(Activity::Tail(hint)) if hint.contains("↑")));
        let preview = preview
            .into_iter()
            .filter_map(|line| match line {
                Activity::Dialogue(s, tone) => Some((s, tone)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(preview.len(), 10);
        for (i, (question, answer)) in [("Color?", "파랑"), ("Label?", "내 답")]
            .into_iter()
            .enumerate()
        {
            let group = &preview[i * 5..][..5];
            assert!(group[0].0.starts_with(" ● "));
            assert!(group[0].0.ends_with(&format!("{}/2", i + 1)));
            assert_eq!(group[1].0, format!(" │ {question}"));
            assert!(matches!(&group[3].1,Tone::User(body) if &group[3].0[body.clone()] == answer));
            assert!(group[2..].iter().all(|(text, _)| layout::cells(text) == 40));
        }
        assert_eq!(reply.prompt, prompt);
        assert_eq!(reply.draft, prompt);
        for height in [2, 8] {
            let rows = view.activity(40, height, &queue);
            assert!(matches!(rows.last(),Some(Activity::Tail(line))
                if line.contains("파랑 · 내 답") && !line.contains("Reply to") && layout::cells(line)<=40));
        }
        assert_eq!(view.display_queued(queue.pop_back().unwrap()), prompt);
        assert!(view.history_rows(40, preview.len()) == preview);
        assert!(
            !view
                .activity(40, 8, &queue)
                .iter()
                .any(|row| matches!(row, Activity::Tail(_)))
        );
        let normal = Queued {
            route: None,
            draft: prompt.into(),
            prompt: prompt.into(),
            answer: None,
        };
        assert_eq!(view.display_queued(normal), prompt);
        assert!(matches!(view.lines.back(),Some(Scrollback::User(m)) if m.text()==prompt));
    }

    #[test]
    fn only_live_blocking_questions_pause_the_turn() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.questions
            .pending
            .push_back(Pending::new("later".into(), vec![color()], None));
        assert!(!view.blocked_on_question());
        let (tx, rx) = oneshot::channel();
        view.questions
            .pending
            .push_back(Pending::new("now".into(), vec![label()], Some(tx)));
        assert!(view.blocked_on_question());
        drop(rx);
        assert!(!view.blocked_on_question());
    }

    #[test]
    fn hidden_pending_questions_still_prevent_reload() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.questions
            .pending
            .push_back(Pending::new("later".into(), vec![color()], None));
        view.questions.dismissed = Some("later".into());
        view.show_new_question();
        assert!(!view.answering());
        assert!(!view.reload_ready());
        view.clear_questions();
        assert!(view.reload_ready());
    }

    #[test]
    fn blocking_preview_is_replaced_only_by_its_own_live_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        let (tx, mut rx) = oneshot::channel();
        let request = Pending::new("q1".into(), vec![color()], Some(tx));
        assert!(
            view.submit_question(request, Some(vec!["파랑".into()]))
                .unwrap()
                .is_none()
        );
        assert!(rx.try_recv().unwrap().contains("파랑"));
        view.question_receipt(
            r#"{"request_id":"q2","status":"pending"}"#,
            &Value::Null,
            None,
        );
        let rows = view.activity(32, 2, &VecDeque::new());
        assert!(matches!(rows.last(), Some(Activity::Tail(line)) if line.contains("파랑")));
        let receipt = serde_json::json!({"request_id":"q1", "status":"answered",
            "answers":[{"question":"색?","answer":"파랑"}]});
        view.question_receipt(&receipt.to_string(), &Value::Null, None);
        assert!(view.submitted_answer().is_none());
        let rows = view.scroll_rows(50, 16);
        assert_eq!(
            rows.iter().filter(|(row, _)| row.contains("색?")).count(),
            1
        );
        assert_eq!(
            rows.iter().filter(|(row, _)| row.contains("파랑")).count(),
            1
        );
        assert!(
            rows.iter()
                .any(|(row, t)| matches!(t, Tone::Question) && row == " │ 색?")
        );
        assert!(
            rows.iter()
                .any(|(row, t)| matches!(t,Tone::User(body) if &row[body.clone()]=="파랑"))
        );
        assert!(!rows.iter().any(|(row, _)| row.contains("Alt+Q")
            || row.contains(" → ")
            || row.contains("answered")));
    }

    #[test]
    fn recall_edits_each_answer_and_restores_cursor_attachments_and_undo() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        view.input.paste("long paste\n".repeat(22));
        view.input.attach(temp.path().join("draft.png"), None);
        view.input.insert("draft".chars());
        view.input.edit(KeyCode::Left);
        let old = (view.input.expanded(), view.input.cursor);
        let mut queue = queued(&mut view, vec![color(), label()], &["빨강", "old\nlabel"]);
        assert!(view.recall_answer(&mut queue));
        assert!(queue.is_empty());
        assert_eq!(view.input.text(), "빨강");
        view.answer_key(KeyCode::Down, KeyModifiers::NONE).unwrap();
        assert_eq!(view.input.text(), "파랑");
        assert!(
            view.answer_key(KeyCode::Enter, KeyModifiers::NONE)
                .unwrap()
                .is_none()
        );
        assert_eq!(view.input.text(), "old\nlabel");
        view.answer_key(KeyCode::Char('u'), KeyModifiers::CONTROL)
            .unwrap();
        view.input.insert("새 답".chars());
        let reply = view
            .answer_key(KeyCode::Enter, KeyModifiers::NONE)
            .unwrap()
            .unwrap();
        assert_eq!(
            reply.prompt,
            "Reply to abc:\nColor?\n파랑\nLabel?\nold\n새 답"
        );
        assert_eq!(reply.answer.unwrap().summary, "파랑 · old 새 답");
        assert_eq!((view.input.expanded(), view.input.cursor), old);
        assert_eq!(view.input.image_count(), 1);
        assert!(view.input.history(false));
        assert!(!view.input.text().contains("draft"));
        assert_eq!(view.input.image_count(), 1);
    }

    #[test]
    fn cancelling_a_recall_withdraws_only_the_answer_and_never_reopens_it() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        view.input.set("draft");
        let mut queue = queued(&mut view, vec![label()], &["keep private"]);
        queue.push_front(Queued {
            route: None,
            draft: "old".into(),
            prompt: "old".into(),
            answer: None,
        });
        assert!(view.recall_answer(&mut queue));
        assert_eq!(queue.len(), 1);
        assert!(!view.recall_answer(&mut queue));
        view.input.set("unsent");
        assert!(
            view.answer_key(KeyCode::Esc, KeyModifiers::NONE)
                .unwrap()
                .is_none()
        );
        view.show_new_question();
        assert!(!view.answering());
        assert!(view.modal.is_none());
        assert_eq!(view.input.text(), "draft");
        assert!(!view.recall_answer(&mut queue));
        assert_eq!(queue.pop_front().unwrap().prompt, "old");
        assert!(queue.is_empty());
    }

    #[test]
    fn recalled_answer_can_outlive_the_turn_without_becoming_a_command() {
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        view.input.set("초안");
        let mut queue = queued(&mut view, vec![label()], &["old"]);
        assert!(view.recall_answer(&mut queue));
        view.finish_turn(&Ok(String::new()));
        assert!(queue.is_empty());
        view.input.set("/new");
        let reply = view
            .answer_key(KeyCode::Enter, KeyModifiers::NONE)
            .unwrap()
            .unwrap();
        assert_eq!(reply.prompt, "Reply to abc:\nLabel?\n/new");
        assert_eq!(view.input.text(), "초안");
        assert!(!view.answering());
    }

    #[test]
    fn paired_bubbles_wrap_clip_and_copy_the_answer_without_its_rail() {
        let card = Card::group(&["어떤 색인가요?"], &["푸른색\n새 줄🙂"])
            .pop()
            .unwrap();
        for width in [8, 12, 24, 60] {
            let full = card.rows(Language::Korean, width, usize::MAX);
            for n in 0..=full.len() {
                assert!(card.rows(Language::Korean, width, n) == full[full.len() - n..]);
            }
            assert!(full.iter().all(|(text, _)| layout::cells(text) <= width));
            let answer: String = full
                .iter()
                .filter(|(_, tone)| matches!(tone.base(), Tone::User(_)))
                .map(|(line, tone)| &line[tone.body_range(line)])
                .collect();
            assert_eq!(answer, "푸른색새 줄🙂");
            if width >= 24 {
                assert_eq!(full[0].0, " ● 질문 1/1");
                assert!(full[2].0.starts_with(REPLY_RAIL));
            }
        }
    }

    #[test]
    fn replay_pairs_followups_by_request_id_across_turns_and_preserves_unrelated_user_text() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let args = json!({"questions":[{"title":"Color?"},{"title":"Label?"}]});
        let pending = json!({"request_id":"abc", "status":"pending"}).to_string();
        let message = "Reply to abc:\nColor?\nblue\nnavy\nLabel?\ncustom";
        for (call, output) in [
            (
                json!({"type":"function_call","name":"request_user_input","call_id":"q","arguments":args.to_string()}),
                json!({"type":"function_call_output","call_id":"q","output":pending}),
            ),
            (
                json!({"role":"assistant","tool_calls":[{"id":"q","function":{
                "name":"request_user_input","arguments":args.to_string()}}]}),
                json!({"role":"tool","tool_call_id":"q","content":pending}),
            ),
            (
                json!({"role":"assistant","content":[
                    {"type":"tool_use","id":"q","name":"request_user_input","input":args}]}),
                json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"q","content":pending}]}),
            ),
        ] {
            agent.session.items = vec![
                json!({"role":"user","content":"ask"}),
                call,
                output,
                json!({"role":"assistant","content":"ok"}),
                json!({"role":"user","content":"Reply to xyz:\nColor?\nplain"}),
                json!({"role":"user","content":"Reply to abc:\nnot matching"}),
                json!({"role":"user","content":message}),
                json!({"role":"user","content":message}),
            ];
            let view = View::new(&agent);
            let cards = view
                .lines
                .iter()
                .filter_map(|l| match l {
                    Scrollback::Question(q) => Some(q.text()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(cards, ["Color?\nblue\nnavy", "Label?\ncustom"]);
            let other = view
                .lines
                .iter()
                .filter_map(|l| match l {
                    Scrollback::User(m) => Some(m.text()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                other,
                [
                    "ask",
                    "Reply to xyz:\nColor?\nplain",
                    "Reply to abc:\nnot matching",
                    message
                ]
            );
        }
    }

    #[test]
    fn skipping_shows_the_question_and_dim_notice_without_a_fake_user_bubble() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        let args = json!({"questions":[{"title":"진행할까요?"}]});
        view.language = Language::Korean;
        view.question_receipt(r#"{"status":"skipped"}"#, &args, None);
        let first = view.history_rows(50, 3);
        assert_eq!(first[1].0, " │ 진행할까요?");
        assert!(matches!(&first[2],(s,Tone::Info) if s.contains("질문 건너뜀")));
        let mut followups = FollowUps::default();
        view.question_receipt(
            r#"{"status":"pending","request_id":"a"}"#,
            &args,
            Some(&mut followups),
        );
        followups
            .display(&mut view, "Reply to a:\nSkipped.")
            .unwrap();
        assert!(view.history_rows(50, 3) == first);
    }

    #[test]
    fn answer_at_replay_boundary_stays_paired_when_older_history_is_expanded() {
        use serde_json::json;
        let temp = tempfile::tempdir().unwrap();
        let mut agent = model_agent(temp.path(), "http://127.0.0.1:1/v1");
        let args = json!({"questions":[{"title":"Original?"}]});
        let result = json!({"status":"pending","request_id":"123abc456def"});
        agent.session.items = vec![
            json!({"role":"user","content":"early"}),
            json!({"type":"function_call","name":"request_user_input","call_id":"q","arguments":args.to_string()}),
            json!({"type":"function_call_output","call_id":"q","output":result.to_string()}),
            json!({"role":"user","content":"Reply to 123abc456def:\nOriginal?\nMy answer"}),
        ];
        agent
            .session
            .items
            .extend((0..39).map(|_| json!({"role":"assistant","content":"more"})));
        let mut view = View::new(&agent);
        assert!(view.earlier.is_some());
        for expand in [false, true] {
            if expand {
                assert!(view.show_earlier());
            }
            let cards: Vec<_> = view
                .lines
                .iter()
                .filter_map(|l| match l {
                    Scrollback::Question(q) => Some(q.text()),
                    _ => None,
                })
                .collect();
            assert_eq!(cards, ["Original?\nMy answer"]);
            assert!(
                !view
                    .lines
                    .iter()
                    .any(|l| l.display(false).contains("Reply to "))
            );
        }
    }
    #[test]
    fn number_and_click_submit_but_unselected_enter_and_typed_digits_do_not() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut v = View::new(&agent);
        v.receive_question(Pending::new(
            "test".into(),
            vec![color(), color(), label()],
            None,
        ));
        v.show_new_question();
        assert!(press(&mut v, KeyCode::Enter).is_none());
        press(&mut v, KeyCode::Char('2'));
        press(&mut v, KeyCode::F(2));
        assert!(!v.answering());
        press(&mut v, KeyCode::F(2));
        let mut hits = vec![];
        let rows = v
            .modal
            .as_ref()
            .unwrap()
            .rows_with_hits(48, 12, 0, v.language, &mut hits);
        let (row, _, _) = hits[0];
        assert!(rows[row].contains("빨강"));
        v.questions.hits = hits;
        assert!(v.question_click(event::MouseEvent {
            kind: event::MouseEventKind::Down(event::MouseButton::Left),
            column: 4,
            row: row as u16,
            modifiers: KeyModifiers::NONE
        }));
        press(&mut v, KeyCode::Enter);
        press(&mut v, KeyCode::Char('2'));
        let reply = press(&mut v, KeyCode::Enter).unwrap();
        assert_eq!(reply.answer.unwrap().values, ["파랑", "빨강", "2"]);
    }

    fn press(view: &mut View, key: KeyCode) -> Option<Queued> {
        view.answer_key(key, KeyModifiers::NONE).unwrap()
    }

    #[test]
    fn questions_expire_untouched_but_keep_typed_and_selected_values_across_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.start_turn();
        view.receive_question(Pending::new("idle".into(), vec![color()], None));
        view.show_new_question();
        view.finish_turn(&Ok(String::new()));
        assert!(view.reload_ready());
        view.start_turn();
        view.input.set("original");
        view.receive_question(Pending::new("draft".into(), vec![color(), label()], None));
        view.receive_question(Pending::new("ignored".into(), vec![label()], None));
        view.show_new_question();
        press(&mut view, KeyCode::Down);
        press(&mut view, KeyCode::Right);
        view.input.insert("한글".chars());
        press(&mut view, KeyCode::Left);
        assert_eq!(view.input.cursor, 1);
        press(&mut view, KeyCode::Esc);
        assert_eq!(view.input.text(), "original");
        view.finish_turn(&Ok(String::new()));
        assert_eq!(view.questions.pending.len(), 1);
        view.show_new_question();
        assert!(!view.answering());
        press(&mut view, KeyCode::F(2));
        assert_eq!(view.input.cursor, 1);
        press(&mut view, KeyCode::Char('국'));
        press(&mut view, KeyCode::BackTab);
        assert_eq!(view.menu_index, 1);
        press(&mut view, KeyCode::Up);
        press(&mut view, KeyCode::Tab);
        assert_eq!(view.input.text(), "한국글");
        let answer = press(&mut view, KeyCode::Enter).unwrap();
        assert_eq!(
            answer.prompt,
            "Reply to draft:\nColor?\n빨강\nLabel?\n한국글"
        );
        assert_eq!(view.input.text(), "original");
    }

    #[test]
    fn questions_wait_reuses_hidden_draft_and_never_replays_a_queued_reply() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        view.receive_question(Pending::new("first".into(), vec![color(), label()], None));
        view.show_new_question();
        press(&mut view, KeyCode::Tab);
        press(&mut view, KeyCode::Char('a'));
        assert!(press(&mut view, KeyCode::Enter).is_none());
        assert!(view.input.text().is_empty()); // skipped field must not auto-select its first option
        press(&mut view, KeyCode::Down);
        press(&mut view, KeyCode::Esc);
        let (tx, mut rx) = oneshot::channel();
        view.receive_question(Pending::new("first".into(), vec![], Some(tx)));
        view.show_new_question();
        assert!(view.blocked_on_question());
        assert_eq!(view.questions.pending.len(), 1);
        assert_eq!(view.menu_index, 1);
        press(&mut view, KeyCode::Enter);
        assert_eq!(view.input.text(), "a");
        assert!(press(&mut view, KeyCode::Enter).is_none());
        let result: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(result["answers"][0]["answer"], "파랑");
        assert_eq!(result["answers"][1]["answer"], "a");
        view.receive_question(Pending::new("late".into(), vec![color()], None));
        view.show_new_question();
        assert!(press(&mut view, KeyCode::Enter).is_none());
        let queued = press(&mut view, KeyCode::Char('1')).unwrap();
        assert!(queued.prompt.starts_with("Reply to late:"));
        let (tx, mut rx) = oneshot::channel();
        view.receive_question(Pending::new("late".into(), vec![], Some(tx)));
        let result: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(result["status"], "not_pending");
        assert!(view.questions.pending.is_empty());
    }

    #[test]
    fn hiding_an_unrelated_draft_exposes_the_wait_and_keeps_both_groups_separate() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = model_agent(tmp.path(), "http://127.0.0.1:1/v1");
        let mut view = View::new(&agent);
        for id in ["draft", "another", "blocked"] {
            view.receive_question(Pending::new(id.into(), vec![label()], None));
        }
        view.show_new_question();
        view.input.set("private draft");
        let (tx, mut rx) = oneshot::channel();
        view.receive_question(Pending::new("blocked".into(), vec![], Some(tx)));
        assert_eq!(view.input.text(), "private draft");
        press(&mut view, KeyCode::Esc);
        view.show_new_question();
        assert!(view.answering());
        assert_eq!(view.questions.pending[0].id, "blocked");
        assert!(view.input.text().is_empty());
        view.input.set("answer");
        assert!(press(&mut view, KeyCode::Enter).is_none());
        assert!(!rx.try_recv().unwrap().contains("private draft"));
        view.finish_turn(&Ok(String::new()));
        press(&mut view, KeyCode::F(2));
        assert_eq!(view.input.text(), "private draft");
        assert_eq!(view.questions.pending.len(), 1);
    }
}
