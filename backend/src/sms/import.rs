//! Reads message exports of the Android app "SMS Import / Export"
//! (https://github.com/tmo1/sms-ie). The app writes a ZIP with a messages.ndjson:
//! one JSON object per message, holding the columns of Android's SMS (or MMS)
//! table as strings. The client unzips it and uploads that file.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::webhook::contact_phone;
use crate::db::{Db, DbError};
use crate::models::{ImportResult, PhoneText};

/// MMS lines can hold embedded data, but nothing sensible is longer than this.
const MAX_LINE: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("This is not a messages export from SMS Import / Export (line {0} is not a message).")]
    NotAMessage(usize),
    #[error("The file contains no messages.")]
    Empty,
    #[error(transparent)]
    Db(#[from] DbError),
}

/// Android's `type` column.
const RECEIVED: i64 = 1;
const SENT: i64 = 2;

/// The columns we need. `type` is on every SMS, `msg_box` on every MMS.
#[derive(Deserialize)]
struct Row {
    r#type: Option<Value>,
    msg_box: Option<Value>,
    address: Option<String>,
    body: Option<String>,
    date: Option<Value>,      // ms; when the phone received or sent it
    date_sent: Option<Value>, // ms; when the network got it, 0 if unknown
    status: Option<Value>,    // delivery report: -1 none, 0 delivered, 32 pending, 64+ failed
}

/// Collects the texts of an export that arrives in pieces.
#[derive(Default)]
pub struct Parser {
    partial_line: Vec<u8>,
    lines: usize,
    texts: Vec<PhoneText>,
    not_supported: usize,
}

impl Parser {
    pub fn push(&mut self, data: &[u8]) -> Result<(), ImportError> {
        let mut pieces = data.split(|&b| b == b'\n');
        let last = pieces.next_back().unwrap_or_default();
        for piece in pieces {
            self.partial_line.extend_from_slice(piece);
            self.end_line()?;
        }
        self.partial_line.extend_from_slice(last);
        if self.partial_line.len() > MAX_LINE {
            return Err(ImportError::NotAMessage(self.lines + 1));
        }
        Ok(())
    }

    /// Stores the texts that are missing. Also returns how many messages were
    /// left out because they are not received or sent texts.
    pub async fn finish(mut self, db: &Db) -> Result<(ImportResult, usize), ImportError> {
        self.end_line()?;
        if self.texts.is_empty() && self.not_supported == 0 {
            return Err(ImportError::Empty);
        }
        let mut phones: HashMap<String, String> = HashMap::new();
        for text in &mut self.texts {
            text.phone = match phones.get(&text.phone) {
                Some(phone) => phone.clone(),
                None => {
                    let phone = contact_phone(db, text.phone.clone()).await?;
                    phones.insert(text.phone.clone(), phone.clone());
                    phone
                }
            };
        }
        Ok((db.import_texts(self.texts).await?, self.not_supported))
    }

    fn end_line(&mut self) -> Result<(), ImportError> {
        self.lines += 1;
        let line = std::mem::take(&mut self.partial_line);
        if line.trim_ascii().is_empty() {
            return Ok(());
        }
        let not_a_message = || ImportError::NotAMessage(self.lines);
        // serde would also accept an array of columns.
        if !line.trim_ascii_start().starts_with(b"{") {
            return Err(not_a_message());
        }
        let row: Row = serde_json::from_slice(&line).map_err(|_| not_a_message())?;
        // A call log, for one, has a type but no messages.
        if row.msg_box.is_none() && (row.r#type.is_none() || row.date.is_none()) {
            return Err(not_a_message());
        }
        match text_of(row) {
            Some(text) => self.texts.push(text),
            None => self.not_supported += 1,
        }
        Ok(())
    }
}

/// None if it is not a text received from or sent to one number.
fn text_of(row: Row) -> Option<PhoneText> {
    if row.msg_box.is_some() {
        return None; // MMS
    }
    let inbound = match integer(row.r#type.as_ref())? {
        RECEIVED => true,
        SENT => false,
        _ => return None, // draft, waiting or failed
    };
    let phone = row.address?.trim().to_string();
    let text = row.body?;
    if phone.is_empty() || phone.contains([',', ';']) || text.is_empty() {
        return None;
    }
    let time = |column: Option<&Value>| {
        integer(column)
            .filter(|&ms| ms > 0)
            .and_then(DateTime::<Utc>::from_timestamp_millis)
    };
    Some(PhoneText {
        phone,
        inbound,
        text,
        at: time(row.date.as_ref())?,
        network_at: time(row.date_sent.as_ref()).filter(|_| inbound),
        delivery_status: (!inbound).then(|| match integer(row.status.as_ref()) {
            Some(0) => "DELIVERED",
            Some(64..) => "FAILED",
            _ => "SENT",
        }),
    })
}

/// The app writes numbers as strings; accept both.
fn integer(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::String(s) => s.trim().parse().ok(),
        value => value.as_i64(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &str) -> Result<Parser, ImportError> {
        let mut parser = Parser::default();
        for piece in data.as_bytes().chunks(7) {
            parser.push(piece)?;
        }
        parser.end_line()?;
        Ok(parser)
    }

    #[test]
    fn export_lines_become_texts() {
        let parsed = parse(concat!(
            r#"{"_id":"1","thread_id":"4","address":"0917 000 0001","date":"1775000000123","date_sent":"1774990000000","read":"1","status":"-1","type":"1","body":"Hi\nñ 👍","sub_id":"2","__display_name":"Juan"}"#,
            "\r\n\n",
            r#"{"address":"+639170000001","date":1775000001000,"date_sent":"0","status":"0","type":2,"body":"ok"}"#,
            "\n",
            r#"{"address":"+639170000001","date":"1775000002000","type":"3","body":"draft"}"#,
            "\n",
            r#"{"address":"+639170000001","date":"1775000002000","type":"5","body":"failed"}"#,
            "\n",
            r#"{"address":"+639170000001;+639170000002","date":"1775000002000","type":"2","body":"group"}"#,
            "\n",
            r#"{"_id":"9","date":"1775000003","msg_box":"1","m_type":"132","__parts":[{"text":"mms"}]}"#,
        ))
        .unwrap();
        assert_eq!(parsed.not_supported, 4);
        let at = |ms| DateTime::from_timestamp_millis(ms).unwrap();
        assert_eq!(
            parsed.texts,
            [
                PhoneText {
                    phone: "0917 000 0001".into(),
                    inbound: true,
                    text: "Hi\nñ 👍".into(),
                    at: at(1775000000123),
                    network_at: Some(at(1774990000000)),
                    delivery_status: None,
                },
                PhoneText {
                    phone: "+639170000001".into(),
                    inbound: false,
                    text: "ok".into(),
                    at: at(1775000001000),
                    network_at: None,
                    delivery_status: Some("DELIVERED"),
                },
            ]
        );
    }

    #[test]
    fn other_files_are_rejected() {
        for (data, line) in [
            ("hello", 1),
            ("[\n{}]", 1), // call log, contacts or the app's 1.x format
            (r#"{"name":"x"}"#, 1),
            (
                "{\"type\":\"1\",\"date\":\"1\",\"address\":\"1\",\"body\":\"a\"}\n{\"type\":",
                2,
            ),
        ] {
            assert!(
                matches!(parse(data), Err(ImportError::NotAMessage(n)) if n == line),
                "{data}"
            );
        }
    }

    #[tokio::test]
    async fn numbers_are_matched_to_contacts() {
        let db = Db::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let parsed = parse(concat!(
            r#"{"address":"09170000001","date":"1775000000000","type":"2","body":"a"}"#,
            "\n",
            r#"{"address":"+639170000001","date":"1775000001000","type":"1","body":"b"}"#,
        ))
        .unwrap();
        let (result, _) = parsed.finish(&db).await.unwrap();
        assert_eq!((result.received, result.sent), (1, 1));
        let (_, session) = db.resolve_inbound("+639170000001", 1).await.unwrap();
        let messages = db.get_messages_by_session(&session.session_id).await;
        assert_eq!(messages.unwrap().len(), 2);

        let empty = Parser::default().finish(&db).await;
        assert!(matches!(empty, Err(ImportError::Empty)));
    }
}
