//! aria-google — the Google Assistant (Dialogflow conversational action)
//! fulfillment protocol. Mirrors aria-alexa: a lenient inbound fulfillment
//! request, classification into a GoogleIntent, and the outbound response.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Inbound Dialogflow (ES) fulfillment request. Parsed leniently — Dialogflow
/// adds fields over time, so unknown keys are ignored and only the fields we
/// read are required (all optional/`default`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct GoogleRequest {
    pub session_id: String,
    pub query_result: QueryResult,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct QueryResult {
    /// The transcript ("play queen", "was sagt psalm 23").
    pub query_text: String,
    /// "input_action" for the opening turn, "default" after, "stop" to end.
    pub action: String,
    pub intent: Option<IntentMeta>,
    /// Slot values of the matched intent (e.g. {"query": "queen"}).
    pub parameters: Option<Value>,
    pub language_code: String,
    pub fulfillment_text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct IntentMeta {
    pub display_name: String,
    pub is_end: bool,
}

impl GoogleRequest {
    /// A slot value from the matched intent's parameters.
    pub fn slot(&self, name: &str) -> Option<String> {
        self.query_result
            .parameters
            .as_ref()
            .and_then(|p| p.get(name))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }
}

/// Everything the Google router can do, derived from the fulfillment request.
#[derive(Debug, Clone, PartialEq)]
pub enum GoogleIntent {
    Launch,
    Help,
    PlayMusic { query: Option<String> },
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    Resume,
    ToggleShuffle,
    Repeat,
    Ask { utterance: String },
    Fallback,
}

impl GoogleIntent {
    /// Classify from a matched intent name first (reliable for the discrete
    /// controls), then fall back to transcript parsing.
    pub fn from_request(r: &GoogleRequest) -> Self {
        if let Some(it) = &r.query_result.intent {
            match it.display_name.to_ascii_lowercase().as_str() {
                "playmusicintent" => {
                    return Self::PlayMusic {
                        query: r.slot("query"),
                    };
                }
                "playintent" | "resumeintent" => return Self::Play,
                "pauseintent" => return Self::Pause,
                "stopintent" | "cancelintent" => return Self::Stop,
                "nextintent" => return Self::Next,
                "previousintent" => return Self::Previous,
                "shuffleintent" => return Self::ToggleShuffle,
                "repeatintent" => return Self::Repeat,
                "helpintent" => return Self::Help,
                "askintent" => {
                    return Self::Ask {
                        utterance: r
                            .slot("utterance")
                            .unwrap_or_else(|| r.query_result.query_text.clone()),
                    };
                }
                _ => {}
            }
        }
        parse_transcript(&r.query_result.query_text)
    }
}

/// Transcript fallback: the action stays open and Google hands us the raw
/// transcript. We classify play vs ask ourselves (the brain handles the rest).
fn parse_transcript(t: &str) -> GoogleIntent {
    let u = t.trim().to_lowercase();
    if u.is_empty() {
        return GoogleIntent::Fallback;
    }
    for p in ["spiel ", "spiele ", "play ", "mach ", "leg "] {
        if let Some(rest) = u.strip_prefix(p) {
            let q = rest.trim();
            if !q.is_empty() {
                return GoogleIntent::PlayMusic {
                    query: Some(q.to_string()),
                };
            }
        }
    }
    match u.as_str() {
        "spiel" | "play" | "resumiere" | "resume" => return GoogleIntent::Play,
        "pause" | "pausiere" | "pausier" => return GoogleIntent::Pause,
        "stop" | "stoppe" | "stopp" | "beende" => return GoogleIntent::Stop,
        "weiter" | "nächster" | "naechster" | "next" => return GoogleIntent::Next,
        "zurück" | "zurueck" | "vorheriger" | "previous" => return GoogleIntent::Previous,
        _ => {}
    }
    GoogleIntent::Ask {
        utterance: t.trim().to_string(),
    }
}

/// Outbound Dialogflow fulfillment response.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleResponse {
    pub fulfillment_text: String,
    pub output_speech: OutputSpeech,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_text: Option<String>,
    /// Keep the action open so follow-ups ("und psalm 24", "weiter") reach us.
    pub expect_user_response: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputSpeech {
    pub text: String,
}

impl GoogleResponse {
    pub fn new(text: impl Into<String>) -> Self {
        let t = text.into();
        Self {
            fulfillment_text: t.clone(),
            output_speech: OutputSpeech { text: t },
            display_text: None,
            expect_user_response: false,
        }
    }

    pub fn expect_response(mut self, b: bool) -> Self {
        self.expect_user_response = b;
        self
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_explicit_intent() {
        let raw = r#"{
            "sessionId": "s",
            "queryResult": {
                "queryText": "spiel queen",
                "intent": { "displayName": "PlayMusicIntent" },
                "parameters": { "query": "queen" }
            }
        }"#;
        let r: GoogleRequest = serde_json::from_str(raw).unwrap();
        assert_eq!(
            GoogleIntent::from_request(&r),
            GoogleIntent::PlayMusic {
                query: Some("queen".into())
            }
        );
    }

    #[test]
    fn fallback_transcript_play() {
        let raw = r#"{"queryResult": {"queryText": "spiel böse buben", "intent": {"displayName": "Default Fallback Intent"}}}"#;
        let r: GoogleRequest = serde_json::from_str(raw).unwrap();
        assert_eq!(
            GoogleIntent::from_request(&r),
            GoogleIntent::PlayMusic {
                query: Some("böse buben".into())
            }
        );
    }

    #[test]
    fn fallback_transcript_ask() {
        let raw = r#"{"queryResult": {"queryText": "was sagt psalm 23", "intent": {"displayName": "Default Fallback Intent"}}}"#;
        let r: GoogleRequest = serde_json::from_str(raw).unwrap();
        assert_eq!(
            GoogleIntent::from_request(&r),
            GoogleIntent::Ask {
                utterance: "was sagt psalm 23".into()
            }
        );
    }

    #[test]
    fn lenient_unknown_fields() {
        // Dialogflow adds keys over time; unknown ones must not break parsing.
        let raw = r#"{"queryResult": {"queryText": "pause", "intent": {"displayName": "PauseIntent", "someNewField": 123}}}"#;
        let r: GoogleRequest = serde_json::from_str(raw).unwrap();
        assert_eq!(GoogleIntent::from_request(&r), GoogleIntent::Pause);
    }

    #[test]
    fn response_shape() {
        let v = GoogleResponse::new("Hallo")
            .expect_response(true)
            .to_value();
        assert_eq!(v["fulfillmentText"], "Hallo");
        assert_eq!(v["outputSpeech"]["text"], "Hallo");
        assert_eq!(v["expectUserResponse"], true);
    }
}
