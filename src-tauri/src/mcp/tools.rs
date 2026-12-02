use super::{checkout_name, normalize_checkout_name};
use crate::{
    config,
    git::{self, Change, Comparison, Line, Repository, WORKTREE},
    review::{self, Store},
    service, tracking,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

struct Tool {
    name: &'static str,
    description: &'static str,
    properties: Value,
    required: &'static [&'static str],
    writes: bool,
}

fn definitions() -> Vec<Tool> {
    let id = json!({"type": "integer", "minimum": 1, "description": "Saved comment ID"});
    let pair = json!({"type": "array", "minItems": 2, "maxItems": 2, "items": {"type": "string"},
        "description": "Two refs from get_repository. Use :worktree: as the right ref for local changes."});
    vec![
        Tool {
            name: "list_repositories",
            description: "List configured checkout paths and their repoId values. Worktrees of the same Git repository are separate checkouts.",
            properties: json!({}),
            required: &[],
            writes: false,
        },
        Tool {
            name: "get_repository",
            description: "Read the checkout, available refs, configured review stack, and working-tree comparison.",
            properties: json!({}),
            required: &[],
            writes: false,
        },
        Tool {
            name: "discover_stack",
            description: "Discover stack layers and fork choices around a branch relative to a base.",
            properties: json!({"base": {"type": "string"}, "branch": {"type": "string"}}),
            required: &["base", "branch"],
            writes: false,
        },
        Tool {
            name: "list_changes",
            description: "List changed files for a branch pair or the working tree, including group and blob IDs.",
            properties: json!({"pair": pair}),
            required: &["pair"],
            writes: false,
        },
        Tool {
            name: "get_patch",
            description: "Read the diff and its patchId for a changed path. Provide its group when a file appears in more than one group.",
            properties: json!({"pair": pair, "path": {"type": "string"}, "group": {"type": "string"}}),
            required: &["pair", "path"],
            writes: false,
        },
        Tool {
            name: "create_comment",
            description: "Save an inline review comment or propose a replacement for the desktop reviewer to apply or dismiss.",
            properties: json!({
                "pair": pair,
                "path": {"type": "string"},
                "group": {"type": "string", "description": "File group from get_patch. Required when the path occurs in multiple groups."},
                "patchId": {"type": "string", "description": "The patchId returned by get_patch for the reviewed file."},
                "side": {"type": "string", "enum": ["old", "new"]},
                "startLine": {"type": "integer", "minimum": 1},
                "endLine": {"type": "integer", "minimum": 1, "description": "Inclusive. Defaults to startLine."},
                "author": {"type": "string", "minLength": 1, "maxLength": 120},
                "body": {"type": "string", "minLength": 1, "maxLength": 32768},
                "suggestion": {"type": "string", "maxLength": 32768, "description": "Replacement text for new-side lines on a local branch. An empty string proposes deleting the lines."}
            }),
            required: &["pair", "path", "patchId", "side", "startLine", "author", "body"],
            writes: true,
        },
        Tool {
            name: "list_commits",
            description: "List commits for a branch comparison.",
            properties: json!({"pair": pair}),
            required: &["pair"],
            writes: false,
        },
        Tool {
            name: "list_comments",
            description: "List saved review threads by ID, including their original anchors, suggestions, replies and status. Pass nextAfterId as afterId to continue.",
            properties: json!({
                "status": {"type": "string", "enum": ["all", "open", "resolved"], "default": "all"},
                "afterId": {"type": "integer", "minimum": 0},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 50}
            }),
            required: &[],
            writes: false,
        },
        Tool {
            name: "get_comment",
            description: "Read one thread with its saved anchor and current matches in the stack or working tree.",
            properties: json!({"id": id}),
            required: &["id"],
            writes: false,
        },
        Tool {
            name: "reply_to_comment",
            description: "Append a reply as the given author. Optional resolved changes the thread status in the same transaction.",
            properties: json!({
                "id": id, "author": {"type": "string", "minLength": 1, "maxLength": 120},
                "body": {"type": "string", "minLength": 1, "maxLength": 32768},
                "resolved": {"type": "boolean"}
            }),
            required: &["id", "author", "body"],
            writes: true,
        },
        Tool {
            name: "edit_comment",
            description: "Edit a saved comment. Read its current body and suggestion with get_comment before editing.",
            properties: json!({
                "id": id, "body": {"type": "string", "maxLength": 32768},
                "expectedBody": {"type": "string"},
                "suggestion": {"type": "string", "maxLength": 32768},
                "expectedSuggestion": {"type": "string"}
            }),
            required: &["id", "body", "expectedBody"],
            writes: true,
        },
        Tool {
            name: "delete_comment",
            description: "Delete a comment and its replies.",
            properties: json!({"id": id}),
            required: &["id"],
            writes: true,
        },
        Tool {
            name: "edit_reply",
            description: "Edit a reply by its ID within the comment. Supply the current body returned by get_comment.",
            properties: json!({
                "id": id, "replyId": id, "expectedBody": {"type": "string"},
                "body": {"type": "string", "minLength": 1, "maxLength": 32768}
            }),
            required: &["id", "replyId", "expectedBody", "body"],
            writes: true,
        },
        Tool {
            name: "delete_reply",
            description: "Delete one reply by its ID within the comment.",
            properties: json!({"id": id, "replyId": id}),
            required: &["id", "replyId"],
            writes: true,
        },
        Tool {
            name: "set_comment_resolved",
            description: "Resolve a review thread, or reopen it with resolved=false.",
            properties: json!({"id": id, "resolved": {"type": "boolean"}}),
            required: &["id", "resolved"],
            writes: true,
        },
        Tool {
            name: "export_review",
            description: "Export the repository's saved review threads and their replies as Markdown.",
            properties: json!({"openOnly": {"type": "boolean", "default": false}}),
            required: &[],
            writes: false,
        },
    ]
}

pub(super) fn list(require_repo_id: bool) -> Vec<Value> {
    definitions()
        .into_iter()
        .map(|mut tool| {
            let mut required = tool.required.to_vec();
            if tool.name != "list_repositories" {
                tool.properties["repoId"] = json!({
                    "type": "string",
                    "description": "Exact checkout identifier returned by list_repositories."
                });
                if require_repo_id {
                    required.push("repoId");
                }
            }
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": {
                    "type": "object", "properties": tool.properties, "required": required,
                    "additionalProperties": false
                },
                "annotations": {
                    "readOnlyHint": !tool.writes,
                    "destructiveHint": matches!(tool.name, "delete_comment" | "delete_reply"),
                    "idempotentHint": !matches!(tool.name, "create_comment" | "reply_to_comment"),
                    "openWorldHint": false
                }
            })
        })
        .collect()
}

pub(super) fn contains(name: &str) -> bool {
    definitions().iter().any(|tool| tool.name == name)
}

#[derive(Deserialize)]
#[serde(
    tag = "tool",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Call {
    GetRepository {},
    DiscoverStack {
        base: String,
        branch: String,
    },
    ListChanges {
        pair: [String; 2],
    },
    GetPatch {
        pair: [String; 2],
        path: String,
        group: Option<String>,
    },
    CreateComment(CreateComment),
    ListCommits {
        pair: [String; 2],
    },
    ListComments {
        status: Option<CommentStatus>,
        after_id: Option<u64>,
        limit: Option<usize>,
    },
    GetComment {
        id: i64,
    },
    ReplyToComment {
        id: i64,
        author: String,
        body: String,
        resolved: Option<bool>,
    },
    EditComment {
        id: i64,
        body: String,
        expected_body: String,
        suggestion: Option<String>,
        expected_suggestion: Option<String>,
    },
    DeleteComment {
        id: i64,
    },
    EditReply {
        id: i64,
        reply_id: i64,
        body: String,
        expected_body: String,
    },
    DeleteReply {
        id: i64,
        reply_id: i64,
    },
    SetCommentResolved {
        id: i64,
        resolved: bool,
    },
    ExportReview {
        open_only: Option<bool>,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateComment {
    pair: [String; 2],
    path: String,
    group: Option<String>,
    patch_id: String,
    side: String,
    start_line: usize,
    end_line: Option<usize>,
    author: String,
    body: String,
    suggestion: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum CommentStatus {
    All,
    Open,
    Resolved,
}

fn stack(repo: &Repository, store: &Store) -> Result<Vec<String>, String> {
    let settings = config::read(&config::path()?)?.unwrap_or_default();
    let saved = if let Some(saved) = settings.repositories.get(&git::path_name(&repo.root)) {
        saved.clone()
    } else if let Some(refs) = store.saved_stack(repo)? {
        let mut saved = config::RepoSettings::default();
        saved.base_branch = refs[0].clone();
        saved.layers = refs[1..].to_vec();
        saved
    } else {
        config::RepoSettings::default()
    };
    service::open_stack(repo, &saved)
}

fn comparison(repo: &Repository, pair: [String; 2]) -> Result<Comparison, String> {
    git::compare(repo, &pair[0], &pair[1])
}

fn changed_file<'a>(
    comparison: &'a Comparison,
    path: &str,
    group: Option<&str>,
) -> Result<&'a Change, String> {
    let normalized;
    let path = if path.contains('\\') && !comparison.files.iter().any(|file| file.path == path) {
        normalized = path.replace('\\', "/");
        &normalized
    } else {
        path
    };
    let mut files = comparison
        .files
        .iter()
        .filter(|file| file.path == path && group.is_none_or(|group| file.group == group));
    let file = files.next().ok_or("Changed file not found.")?;
    if files.next().is_some() {
        return Err("Specify a group to identify this changed file.".into());
    }
    Ok(file)
}

fn patch_id(repo: &Repository, c: &Comparison, f: &Change, lines: &[Line]) -> String {
    let snapshot = json!([
        checkout_name(&repo.root),
        c.left,
        c.right,
        c.left_tip,
        c.base,
        c.head,
        f,
        lines
    ]);
    format!("{:x}", Sha256::digest(snapshot.to_string()))
}

fn create_comment(
    repo: &Repository,
    store: &mut Store,
    request: CreateComment,
) -> Result<Value, String> {
    let author = request.author.trim();
    let body = request.body.trim();
    if author.is_empty() || author.len() > 120 || body.is_empty() || body.len() > 32_768 {
        return Err(
            "Supply a comment of up to 32768 bytes and an author of up to 120 bytes.".into(),
        );
    }
    if !matches!(request.side.as_str(), "old" | "new") {
        return Err("Choose the old or new side of the patch.".into());
    }
    let c = comparison(repo, request.pair)?;
    let f = changed_file(&c, &request.path, request.group.as_deref())?;
    let patch = git::patch(repo, &c, f)?;
    if patch_id(repo, &c, f, &patch) != request.patch_id {
        return Err("The reviewed patch changed. Call get_patch and review it again.".into());
    }
    let first = request.start_line;
    let last = request.end_line.unwrap_or(first);
    if first == 0 || last < first {
        return Err("Choose a consecutive line range in one patch hunk.".into());
    }
    let selected: Vec<_> = patch
        .iter()
        .filter(|line| review::num(line, &request.side).is_some_and(|n| first <= n && n <= last))
        .cloned()
        .collect();
    if selected.len() != last - first + 1
        || selected.first().map(|line| line.hunk) != selected.last().map(|line| line.hunk)
    {
        return Err("Choose a consecutive line range in one patch hunk.".into());
    }
    let mut note = review::make_note(&c, f, &selected, &request.side, body, &patch);
    note["author"] = json!(author);
    if let Some(code) = request.suggestion {
        if code.len() > 32_768 {
            return Err("Supply a replacement of up to 32768 bytes.".into());
        }
        let branch = if c.right == WORKTREE {
            &c.left
        } else {
            &c.right
        };
        if !branch.starts_with("refs/heads/") {
            return Err("Choose a local branch for the suggestion.".into());
        }
        review::set_suggestion(&mut note, f, &selected, code)?;
        note["target_branch"] = json!(branch);
    }
    let id = store.save(repo, &note, None)?;
    Ok(json!({"comment": comment(repo, store, id)?}))
}

fn comment(repo: &Repository, store: &Store, id: i64) -> Result<Value, String> {
    store
        .note(repo, id)?
        .ok_or_else(|| "Comment not found.".into())
}

pub(super) fn call(
    repositories: &BTreeMap<String, PathBuf>,
    name: &str,
    mut args: Value,
) -> Result<Value, String> {
    let fields = args.as_object_mut().ok_or("Expected named arguments.")?;
    if name == "list_repositories" {
        if !fields.is_empty() {
            return Err("list_repositories takes no arguments.".into());
        }
        let entries: Vec<_> = repositories
            .iter()
            .map(|(id, path)| json!({"repoId": id, "path": checkout_name(path)}))
            .collect();
        return Ok(json!({"repositories": entries}));
    }
    let requested = fields.remove("repoId");
    let (id, root) = match requested {
        Some(value) => {
            let id = value.as_str().ok_or("repoId must be a string.")?;
            repositories
                .get_key_value(id)
                .or_else(|| {
                    let normalized = normalize_checkout_name(id);
                    let (key, root) = repositories.get_key_value(&normalized)?;
                    let path = checkout_name(root);
                    let suffix = key.strip_prefix(&path)?;
                    (suffix.is_empty()
                        || suffix
                            .strip_prefix('#')
                            .is_some_and(|n| n.parse::<usize>().is_ok()))
                    .then_some((key, root))
                })
                .ok_or("Unknown repoId. Call list_repositories.")?
        }
        None if repositories.len() == 1 => repositories.first_key_value().unwrap(),
        None => return Err("repoId is required. Call list_repositories.".into()),
    };
    let mut result = call_repository(root, name, args)?;
    result["repoId"] = json!(id);
    Ok(result)
}

fn call_repository(root: &Path, name: &str, mut args: Value) -> Result<Value, String> {
    let fields = args.as_object_mut().ok_or("Expected named arguments.")?;
    if fields.insert("tool".into(), json!(name)).is_some() {
        return Err("Unexpected tool argument.".into());
    }
    let call: Call = serde_json::from_value(args).map_err(|e| e.to_string())?;
    let repo = git::open_repo(root)?;
    if repo.root != root {
        return Err("The configured checkout is no longer available.".into());
    }
    match call {
        Call::DiscoverStack { base, branch } => {
            let (refs, alternatives) = git::discover_stack(&repo, &base, &branch)?;
            return Ok(json!({"stack": refs, "alternatives": alternatives}));
        }
        Call::ListChanges { pair } => return Ok(json!({"comparison": comparison(&repo, pair)?})),
        Call::GetPatch { pair, path, group } => {
            let c = comparison(&repo, pair)?;
            let file = changed_file(&c, &path, group.as_deref())?;
            let lines = git::patch(&repo, &c, file)?;
            return Ok(json!({
                "file": file, "base": c.base, "head": c.head, "lines": lines,
                "patchId": patch_id(&repo, &c, file, &lines)
            }));
        }
        Call::ListCommits { pair } => {
            return Ok(json!({"commits": git::commits(&repo, &comparison(&repo, pair)?)?}));
        }
        _ => {}
    }

    let mut store = Store::open()?;
    match call {
        Call::GetRepository {} => {
            let mut repository = json!(repo);
            repository["root"] = json!(checkout_name(&repo.root));
            Ok(json!({
                "repository": repository,
                "stack": stack(&repo, &store)?,
                "workingTreePair": [repo.checkout, WORKTREE]
            }))
        }
        Call::CreateComment(request) => create_comment(&repo, &mut store, request),
        Call::ListComments {
            status,
            after_id,
            limit,
        } => {
            let limit = limit.unwrap_or(50);
            if !(1..=100).contains(&limit) {
                return Err("limit must be between 1 and 100.".into());
            }
            let after = i64::try_from(after_id.unwrap_or(0))
                .map_err(|_| "afterId exceeds the supported comment ID range.")?;
            let resolved = match status {
                Some(CommentStatus::Open) => Some(false),
                Some(CommentStatus::Resolved) => Some(true),
                _ => None,
            };
            let mut notes = store.notes_after(&repo, after, resolved, (limit + 1) as i64)?;
            let next = if notes.len() > limit {
                notes.pop();
                notes.last().map(|note| &note["id"])
            } else {
                None
            };
            Ok(json!({"comments": notes, "nextAfterId": next}))
        }
        Call::GetComment { id } => {
            let note = comment(&repo, &store, id)?;
            let mut locations = tracking::locate_notes(
                &repo,
                &stack(&repo, &store)?,
                None,
                std::slice::from_ref(&note),
            );
            let left = review::s(&note, "left");
            let right = review::s(&note, "right");
            let matches = locations.entry(id).or_default();
            if right != WORKTREE
                && !matches
                    .iter()
                    .any(|m| m["left"] == left && m["right"] == right)
            {
                // The tracking pass skips branch notes whose original tips still match.
                if let Ok(c) = git::compare(&repo, left, right) {
                    if let Some(file) = c
                        .files
                        .iter()
                        .find(|f| review::note_matches_file(&c, f, &note))
                    {
                        matches.push(tracking::location_for(&c, file, &note));
                    }
                }
            }
            Ok(json!({"comment": note, "locations": matches}))
        }
        Call::ReplyToComment {
            id,
            author,
            body,
            resolved,
        } => {
            store.reply(&repo, id, &author, &body, resolved)?;
            Ok(json!({"comment": comment(&repo, &store, id)?}))
        }
        Call::EditComment {
            id,
            body,
            expected_body,
            suggestion,
            expected_suggestion,
        } => {
            let mut original = comment(&repo, &store, id)?;
            let body = body.trim();
            if body.len() > 32_768 || (body.is_empty() && !original["suggestion"].is_string()) {
                return Err("Supply a comment of up to 32768 bytes.".into());
            }
            let mut edited = original.clone();
            original["body"] = json!(expected_body);
            edited["body"] = json!(body);
            if let Some(code) = suggestion {
                let previous = original["suggestion"]
                    .as_str()
                    .ok_or("This comment has no suggestion.")?;
                let expected = expected_suggestion
                    .ok_or("Supply expectedSuggestion when editing a suggestion.")?;
                if code.len() > 32_768 {
                    return Err("Supply a replacement of up to 32768 bytes.".into());
                }
                if code != previous
                    && code == review::suggestion_source(&original)
                    && original.get("applied_location").is_none()
                {
                    return Err("Edit the replacement first.".into());
                }
                original["suggestion"] = json!(expected);
                edited["suggestion"] = json!(code);
            }
            store.save(&repo, &edited, Some(&original))?;
            Ok(json!({"comment": comment(&repo, &store, id)?}))
        }
        Call::DeleteComment { id } => {
            store.delete(&repo, id)?;
            Ok(json!({"id": id}))
        }
        Call::EditReply {
            id,
            reply_id,
            body,
            expected_body,
        } => {
            store.edit_reply(&repo, id, reply_id, &expected_body, &body)?;
            Ok(json!({"comment": comment(&repo, &store, id)?}))
        }
        Call::DeleteReply { id, reply_id } => {
            store.delete_reply(&repo, id, reply_id)?;
            Ok(json!({"comment": comment(&repo, &store, id)?}))
        }
        Call::SetCommentResolved { id, resolved } => {
            if !store.set_resolved(&repo, id, resolved)? {
                return Err("Comment not found.".into());
            }
            Ok(json!({"comment": comment(&repo, &store, id)?}))
        }
        Call::ExportReview { open_only } => {
            let notes = store.notes(&repo)?;
            let locations = tracking::locate_notes(&repo, &stack(&repo, &store)?, None, &notes);
            Ok(json!({
                "markdown": review::markdown(&repo, None, &notes, &locations, open_only.unwrap_or(false))
            }))
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
#[path = "tools_tests.rs"]
mod tests;
