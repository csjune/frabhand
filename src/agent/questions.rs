//! A question belongs to the interactive host. Only a blocking answer is a tool result.
use crate::config::Provider;
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub title: String,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    questions: Vec<Question>,
    #[serde(default)]
    wait: bool,
}

pub struct Pending {
    pub id: String,
    pub questions: Vec<Question>,
    reply: Option<oneshot::Sender<String>>,
}

impl Pending {
    pub fn new(
        id: String,
        questions: Vec<Question>,
        reply: Option<oneshot::Sender<String>>,
    ) -> Self {
        Self {
            id,
            questions,
            reply,
        }
    }

    /// A wait-only call carries a reply channel, never a second copy of the sheet.
    pub fn attach_wait(self, existing: Option<&mut Self>) {
        if let Some(request) = existing.filter(|q| q.id == self.id && !q.blocking()) {
            request.reply = self.reply;
        } else if let Some(reply) = self.reply {
            // An answer already queued as a user message must not be sent a second time.
            let _ = reply.send(json!({"status":"not_pending", "request_id":self.id}).to_string());
        }
    }

    pub fn blocking(&self) -> bool {
        self.reply.is_some()
    }
    pub fn cancelled(&self) -> bool {
        self.reply.as_ref().is_some_and(oneshot::Sender::is_closed)
    }

    pub fn answer(self, answers: Option<Vec<String>>) -> Result<Option<String>> {
        Ok(self.submit(answers.as_deref())?.map(|(_, prompt)| prompt))
    }

    /// Only a follow-up can be edited before delivery. A blocking reply is consumed exactly once.
    pub fn submit(self, answers: Option<&[String]>) -> Result<Option<(Self, String)>> {
        let mut result = json!({"request_id":self.id,"status":"skipped"});
        let mut message = format!("Reply to {}:", self.id);
        if let Some(answers) = answers {
            ensure!(
                answers.len() == self.questions.len()
                    && answers.iter().all(|s| !s.trim().is_empty()),
                "Answer each question before submitting."
            );
            result["status"] = json!("answered");
            let mut pairs = vec![];
            for (q, a) in self.questions.iter().zip(answers) {
                let a = a.trim();
                pairs.push(json!({"question":q.title,"answer":a}));
                message.push_str(&format!("\n{}\n{a}", q.title));
            }
            result["answers"] = Value::Array(pairs);
        } else {
            message.push_str("\nSkipped.");
        }
        if let Some(reply) = self.reply {
            ensure!(
                reply.send(result.to_string()).is_ok(),
                "This question is no longer pending."
            );
            Ok(None)
        } else {
            Ok(Some((self, message)))
        }
    }
}

pub(super) fn advertise(provider: Provider, body: &mut Value) {
    let Some(tools) = body["tools"].as_array_mut() else {
        return;
    };
    let mut spec: Value =
        serde_json::from_str(include_str!("question.json")).expect("question spec");
    let description = spec["description"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect::<Vec<_>>()
        .join(" ");
    spec["description"] = description.into();
    let kind = spec.as_object_mut().unwrap().remove("type").unwrap();
    match provider {
        Provider::OpenaiResponses => {
            spec["type"] = kind;
            // Strict mode would require request_id even on the initial call.
            spec["strict"] = json!(false);
        }
        Provider::OpenaiChat => spec = json!({"type":kind,"function":spec}),
        Provider::Anthropic => {
            let parameters = spec.as_object_mut().unwrap().remove("parameters").unwrap();
            spec["input_schema"] = parameters;
        }
        Provider::Copilot => (),
    }
    tools.push(spec);
}

pub(super) async fn ask(
    tx: &mpsc::UnboundedSender<Pending>,
    args: &Value,
    on_wait: impl FnOnce(),
) -> Result<String> {
    if let Some(id) = args.get("request_id") {
        let id = id.as_str().unwrap_or_default();
        ensure!(
            args.as_object().is_some_and(|a| a.len() == 2)
                && args["wait"] == true
                && id.len() == 12
                && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "provide only a pending request_id and wait=true"
        );
        let (send, receive) = oneshot::channel();
        ensure!(
            tx.send(Pending::new(id.into(), vec![], Some(send))).is_ok(),
            "Terminal disconnected"
        );
        on_wait();
        return Ok(receive.await?);
    }
    let Args { questions, wait } =
        Args::deserialize(args).map_err(|_| anyhow::anyhow!("Invalid question arguments"))?;
    ensure!(
        (1..=3).contains(&questions.len()),
        "provide one to three questions"
    );
    for q in &questions {
        ensure!(
            q.options.len() <= 6,
            "provide at most six options per question"
        );
        for text in std::iter::once(&q.title).chain(&q.options) {
            ensure!(
                !text.trim().is_empty()
                    && text.chars().count() <= 500
                    && !text.contains(char::is_control)
                    && !text.contains(['\u{2028}', '\u{2029}']),
                "use non-empty, single-line questions and options up to 500 characters each"
            );
        }
    }
    let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
    let (send, receive) = oneshot::channel();
    let result = json!({"status":"pending","request_id":id});
    ensure!(
        tx.send(Pending::new(id, questions, wait.then_some(send)))
            .is_ok(),
        "Terminal disconnected"
    );
    if wait {
        on_wait();
        Ok(receive.await?)
    } else {
        Ok(result.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_an_enabled_interactive_host_adds_the_provider_specific_tool() {
        let mut cfg =
            crate::config::Config::new(Default::default(), Default::default(), false).unwrap();
        for provider in [
            Provider::OpenaiResponses,
            Provider::OpenaiChat,
            Provider::Anthropic,
            Provider::Copilot,
        ] {
            cfg.provider = provider;
            let mut body = crate::provider::request(&cfg, &[], "prompt", "session", false);
            let original = body["tools"][0].clone();
            assert_eq!(body["tools"].as_array().unwrap().len(), 1);
            advertise(provider, &mut body);
            assert_eq!(body["tools"][0], original);
            let mut tool = &body["tools"][1];
            if provider == Provider::OpenaiChat {
                tool = &tool["function"];
            }
            assert_eq!(tool["name"], "request_user_input");
            let help = tool["description"].as_str().unwrap();
            assert!(
                help.contains("Avoid routine confirmation")
                    && help.contains("Silence is not consent")
            );
            let key = if provider == Provider::Anthropic {
                "input_schema"
            } else {
                "parameters"
            };
            assert_eq!(tool[key]["properties"]["questions"]["maxItems"], 3);
        }
    }

    #[tokio::test]
    async fn late_answer_is_a_message_but_a_blocking_answer_is_the_only_result() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let args = json!({"questions":[{"title":"Which?","options":["A"]}]});
        let result: Value =
            serde_json::from_str(&ask(&tx, &args, || panic!("not blocking")).await.unwrap())
                .unwrap();
        let q = rx.recv().await.unwrap();
        assert_eq!(result["request_id"], q.id);
        let expected = format!("Reply to {}:\nWhich?\nB", q.id);
        assert_eq!(q.answer(Some(vec!["B".into()])).unwrap(), Some(expected));
        let task = tokio::spawn(async move {
            let mut args = args;
            args["wait"] = json!(true);
            ask(&tx, &args, || {}).await
        });
        let q = rx.recv().await.unwrap();
        assert!(q.blocking());
        assert!(!task.is_finished());
        assert!(q.answer(None).unwrap().is_none());
        let result: Value = serde_json::from_str(&task.await.unwrap().unwrap()).unwrap();
        assert_eq!(result["status"], "skipped");
    }
    #[tokio::test]
    async fn invalid_questions_are_never_queued() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for args in [
            json!({"request_id":"abc123def456"}),
            json!({"request_id":"abc123def456","wait":false}),
            json!({"request_id":"abc123def456","wait":true,"questions":[{"title":"?"}]}),
            json!({"request_id":null,"wait":true}),
            json!({"questions":[]}),
            json!({"questions":[],"wait":true}),
            json!({"questions":[{"title":"x\ny"}]}),
            json!({"questions":[{"title":"?","options":vec!["x";7]}]}),
            json!({"questions":[{"title":"?"}],"wait":1}),
        ] {
            assert!(ask(&tx, &args, || panic!("not queued")).await.is_err());
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn waiting_on_a_pending_id_replaces_only_the_reply_channel() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let args = json!({"questions":[{"title":"Name?"}]});
        ask(&tx, &args, || panic!()).await.unwrap();
        let mut old = rx.recv().await.unwrap();
        let args = json!({"request_id":old.id,"wait":true});
        let (answer, ()) = tokio::join!(ask(&tx, &args, || {}), async {
            let wait = rx.recv().await.unwrap();
            assert!(wait.questions.is_empty());
            wait.attach_wait(Some(&mut old));
            assert!(old.answer(Some(vec!["Grace".into()])).unwrap().is_none());
        });
        let answer: Value = serde_json::from_str(&answer.unwrap()).unwrap();
        assert_eq!(args["request_id"], answer["request_id"]);
        assert_eq!(answer["answers"][0]["answer"], "Grace");
    }
}
