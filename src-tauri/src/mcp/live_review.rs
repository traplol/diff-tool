use super::desktop;
use crate::{
    git::{self, Repository},
    review::Store,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{net::SocketAddr, path::Path};

pub(super) const PATH: &str = "/desktop/live-review";

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Operation {
    List {
        after_id: i64,
    },
    Edit {
        note: Value,
        original: Value,
    },
    Reply {
        id: i64,
        author: String,
        body: String,
    },
    EditReply {
        id: i64,
        reply_id: i64,
        expected_body: String,
        body: String,
    },
    DeleteReply {
        id: i64,
        reply_id: i64,
    },
    Resolve {
        id: i64,
        value: bool,
    },
    Delete {
        id: i64,
    },
    Apply {
        selection: Box<ApplySelection>,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ApplySelection {
    pub stack: Vec<String>,
    pub pair: [String; 2],
    pub left_tip: String,
    pub base: String,
    pub head: String,
    pub path: String,
    pub group: String,
    pub file_version: Value,
    pub original: Value,
}

#[derive(Clone)]
pub(crate) struct Client {
    path: String,
    database: Option<String>,
    pending_after: Option<i64>,
}

impl Client {
    pub(crate) fn for_checkout(root: &Path) -> Option<Self> {
        if !desktop::uses_wsl_review(root) {
            return None;
        }
        Some(Self {
            path: git::path_name(root),
            database: None,
            pending_after: None,
        })
    }

    pub(crate) fn queue_push(&mut self, id: i64) {
        let after_id = id - 1;
        self.pending_after = Some(
            self.pending_after
                .map_or(after_id, |pending| pending.min(after_id)),
        );
    }

    fn send(
        &self,
        addr: SocketAddr,
        database: Option<&str>,
        operation: Operation,
    ) -> Result<Value, String> {
        let message = json!({"path": self.path, "database": database, "operation": operation});
        desktop::post_desktop(addr, PATH, &message.to_string(), "sync the WSL review")
    }

    pub(crate) fn change(&self, operation: Operation) -> Result<(), String> {
        let database = self
            .database
            .as_deref()
            .ok_or("Wait for the WSL review to connect.")?;
        self.send(desktop::configured_address()?, Some(database), operation)?;
        Ok(())
    }

    pub(crate) fn refresh(
        &mut self,
        local: &Store,
        repo: &Repository,
    ) -> Result<(Vec<Value>, Option<String>), String> {
        self.refresh_at(desktop::configured_address()?, local, repo)
    }

    fn refresh_at(
        &mut self,
        addr: SocketAddr,
        local: &Store,
        repo: &Repository,
    ) -> Result<(Vec<Value>, Option<String>), String> {
        let mut page = self.send(addr, None, Operation::List { after_id: 0 })?;
        let database = page["database"]
            .as_str()
            .ok_or("WSL MCP did not identify its review database.")?
            .to_owned();
        let pending_after = match &self.database {
            Some(previous) if previous != &database => {
                return Err(
                    "The WSL review database changed. Reopen Branchline to connect to it.".into(),
                );
            }
            Some(_) => self.pending_after,
            None => Some(0),
        };
        let push_warning = if let Some(after_id) = pending_after {
            let push = || {
                let pending = local.notes_after(repo, after_id, None, -1)?;
                if pending.is_empty() {
                    return Ok(false);
                }
                desktop::send_comments(addr, &self.path, &local.comment_source()?, &pending)?;
                Ok(true)
            };
            match push() {
                Ok(sent) => {
                    self.pending_after = None;
                    if sent {
                        page = self.send(addr, Some(&database), Operation::List { after_id: 0 })?;
                    }
                    None
                }
                Err(error) => {
                    self.pending_after = Some(after_id);
                    Some(error)
                }
            }
        } else {
            None
        };

        let mut notes = Vec::new();
        let mut after_id = 0;
        loop {
            notes.append(
                page["notes"]
                    .as_array_mut()
                    .ok_or("WSL MCP did not return a comment page.")?,
            );
            let Some(next) = page["next_after_id"].as_i64() else {
                break;
            };
            if next <= after_id {
                return Err("WSL MCP returned an out-of-order comment page.".into());
            }
            after_id = next;
            page = self.send(addr, Some(&database), Operation::List { after_id })?;
        }
        self.database = Some(database);
        Ok((notes, push_warning))
    }
}

#[cfg(target_os = "linux")]
pub(super) fn handle(server: &super::Server, message: Value) -> Result<Value, String> {
    let distro = std::env::var("WSL_DISTRO_NAME")
        .map_err(|_| "Connect to Branchline MCP running in the checkout's WSL distribution.")?;
    execute(server, message, &distro, &mut Store::open()?)
}

#[cfg(target_os = "linux")]
fn execute(
    server: &super::Server,
    message: Value,
    distro: &str,
    store: &mut Store,
) -> Result<Value, String> {
    #[derive(Deserialize)]
    struct Request {
        path: String,
        database: Option<String>,
        operation: Operation,
    }

    let request: Request = serde_json::from_value(message).map_err(|error| error.to_string())?;
    let path = super::wsl_checkout_path(&request.path, distro)?
        .ok_or("Expected the Windows share path of a WSL checkout.")?;
    let database = store.comment_source()?;
    if let Operation::List { after_id } = request.operation {
        if request.database.as_ref().is_some_and(|id| id != &database) {
            return Err("The WSL review database changed. Refresh the review.".into());
        }
        let known = super::registered_id(&server.repositories.lock().unwrap(), &path).is_some();
        let root = if known {
            path
        } else {
            let root = git::open_repo(&path)?.root;
            super::register_root(server, root.clone());
            root
        };
        return page(store, &root, database, after_id);
    }
    if request.database.as_ref() != Some(&database) {
        return Err("The WSL review database changed. Refresh the review.".into());
    }
    let repo = git::open_repo(&path)?;
    match request.operation {
        Operation::Edit { note, original } => {
            if !note["id"].as_i64().is_some_and(|id| id > 0) {
                return Err("Expected a saved comment ID.".into());
            }
            store.save(&repo, &note, Some(&original))?;
        }
        Operation::Reply { id, author, body } => store.reply(&repo, id, &author, &body, None)?,
        Operation::EditReply {
            id,
            reply_id,
            expected_body,
            body,
        } => store.edit_reply(&repo, id, reply_id, &expected_body, &body)?,
        Operation::DeleteReply { id, reply_id } => store.delete_reply(&repo, id, reply_id)?,
        Operation::Resolve { id, value } => {
            if !store.set_resolved(&repo, id, value)? {
                return Err("This comment was deleted. Refresh the review.".into());
            }
        }
        Operation::Delete { id } => store.delete(&repo, id)?,
        Operation::Apply { selection } => {
            crate::service::apply_live_suggestion(store, &repo, *selection)?
        }
        Operation::List { .. } => unreachable!(),
    }
    Ok(json!({}))
}

#[cfg(not(target_os = "linux"))]
pub(super) fn handle(_: &super::Server, _: Value) -> Result<Value, String> {
    Err("Connect to Branchline MCP running in the checkout's WSL distribution.".into())
}

#[cfg(target_os = "linux")]
fn page(store: &Store, root: &Path, database: String, after: i64) -> Result<Value, String> {
    let mut notes = Vec::new();
    let mut size = 1024;
    let mut next = None;
    for note in store.notes_at(root, after, None, 101)? {
        let note_size = note.to_string().len() + 1;
        if notes.len() == 100 || size + note_size > super::COMMENT_PUSH_LIMIT {
            next = Some(
                notes
                    .last()
                    .and_then(|note: &Value| note["id"].as_i64())
                    .ok_or("A WSL review comment is too large to display.")?,
            );
            break;
        }
        size += note_size;
        notes.push(note);
    }
    Ok(json!({"database": database, "notes": notes, "next_after_id": next}))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{
        collections::BTreeMap,
        fs,
        sync::{Arc, Mutex},
    };
    use tokio::sync::Semaphore;

    #[test]
    fn pulls_agent_comments_when_a_windows_comment_cannot_be_pushed() {
        let dir = tempfile::tempdir().unwrap();
        git::git(dir.path(), &["init", "-qb", "main"]).unwrap();
        let repo = git::open_repo(dir.path()).unwrap();
        let mut local = Store::at(&dir.path().join("reviews")).unwrap();
        local
            .save(
                &repo,
                &json!({"body": "x".repeat(super::super::COMMENT_PUSH_LIMIT)}),
                None,
            )
            .unwrap();
        let (addr, server) = desktop::tests::reply(
            "200 OK",
            "",
            r#"{"database":"wsl","notes":[{"id":1,"body":"Agent comment"}],"next_after_id":null}"#,
            std::time::Duration::ZERO,
        );
        let mut client = Client {
            path: r"\\wsl$\Ubuntu\repo".into(),
            database: None,
            pending_after: None,
        };
        let (notes, warning) = client.refresh_at(addr, &local, &repo).unwrap();
        assert_eq!(notes[0]["body"], "Agent comment");
        assert!(warning.unwrap().contains("too large to push"));
        assert_eq!(client.pending_after, Some(0));
        assert!(server
            .join()
            .unwrap()
            .starts_with("POST /desktop/live-review "));
    }

    #[test]
    fn a_wsl_review_reply_shares_the_agents_thread_and_checks_database_identity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkout");
        fs::create_dir(&root).unwrap();
        git::git(&root, &["init", "-qb", "main"]).unwrap();
        let repo = git::open_repo(&root).unwrap();
        let mut store = Store::at(&dir.path().join("reviews")).unwrap();
        let id = store
            .save(&repo, &json!({"body":"Agent's comment"}), None)
            .unwrap();
        let server = super::super::Server {
            repositories: Mutex::new(BTreeMap::new()),
            port: 8765,
            token: None,
            workers: Arc::new(Semaphore::new(1)),
            last_client_request: Mutex::new(None),
        };
        let path = format!(
            "//wsl.localhost/Ubuntu-Test{}",
            git::path_name(&repo.root).replace('/', "\\")
        );
        let mut call = |database: Option<&str>, operation| {
            execute(
                &server,
                json!({"path": path, "database": database, "operation": operation}),
                "Ubuntu-Test",
                &mut store,
            )
        };
        let first = call(None, Operation::List { after_id: 0 }).unwrap();
        assert_eq!(first["notes"][0]["id"], id);
        let database = first["database"].as_str().unwrap();
        let reply = || Operation::Reply {
            id,
            author: "Reviewer".into(),
            body: "I will take this.".into(),
        };
        assert!(call(Some("unrelated database"), reply())
            .unwrap_err()
            .contains("changed"));
        call(Some(database), reply()).unwrap();
        call(
            Some(database),
            Operation::EditReply {
                id,
                reply_id: 1,
                expected_body: "I will take this.".into(),
                body: "I took this.".into(),
            },
        )
        .unwrap();
        let current =
            call(Some(database), Operation::List { after_id: 0 }).unwrap()["notes"][0].clone();
        assert_eq!(
            current["replies"],
            json!([{"id":1,"author":"Reviewer","body":"I took this."}])
        );
        assert_eq!(current["resolved"], false);
        call(Some(database), Operation::DeleteReply { id, reply_id: 1 }).unwrap();
        assert_eq!(
            store.note(&repo, id).unwrap().unwrap()["replies"],
            json!([])
        );
    }
}
