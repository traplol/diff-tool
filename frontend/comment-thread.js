import { button, draftStorage, el, inputArea, replyFields } from "./dialogs.js";
import { appendReplies, labelPath, spans, validateReplacement } from "./review-ui.js";

function submitForm(form, label, save, cancel) {
  const actions = el("div", null, "thread-actions");
  const send = el("button", label, "primary");
  send.type = "submit";
  actions.append(send);
  const discard = cancel && button("Discard edit", cancel);
  if (discard) actions.append(discard);
  const error = el("span", null, "thread-error");
  error.setAttribute("role", "alert");
  actions.append(error);
  form.append(actions);
  form.onsubmit = async (event) => {
    event.preventDefault();
    if (send.disabled) return;
    send.disabled = true;
    if (discard) discard.disabled = true;
    error.textContent = "";
    try {
      await save();
    } catch (err) {
      error.textContent = String(err);
    } finally {
      send.disabled = false;
      if (discard) discard.disabled = false;
    }
  };
  form.onkeydown = (event) => {
    if (!(event.ctrlKey || event.metaKey) || event.key !== "Enter") return;
    event.preventDefault();
    send.click();
  };
  return actions;
}

function codeExcerpt(label, content, hint) {
  const section = el("section", null, "thread-code-block");
  section.append(el("h3", label));
  if (hint) section.append(el("p", hint, "thread-meta"));
  const pre = el("pre", content);
  pre.tabIndex = 0;
  pre.setAttribute("aria-label", label);
  section.append(pre);
  return section;
}

export function createCommentThread(container) {
  let current;
  let view;

  function focusReply(author) {
    if (!view) return;
    const { name, message, remember } = view.reply;
    if (message.readOnly) return;
    if (author) {
      const mention = "@" + author + " ";
      if (!message.value.startsWith(mention)) {
        message.value = mention + message.value;
        remember();
      }
    }
    const field = name.value || author ? message : name;
    field.focus({ preventScroll: true });
    field.closest("form").scrollIntoView({ block: "nearest" });
  }

  function editComment() {
    if (!view || view.editor) return view?.editor?.querySelector("textarea")?.focus();
    const target = view;
    const original = current.note;
    const storage = draftStorage("compose", current.editKey);
    const draft = storage.load();
    const form = el("form", null, "thread-form");
    const hasSuggestion = typeof original.suggestion === "string";
    const applied = Boolean(original.applied_location);
    const message = inputArea(form, "Comment", draft?.body ?? original.body ?? "", 4);
    const replacement = hasSuggestion
      ? inputArea(form, "Proposed replacement",
        (applied ? undefined : draft?.replacement) ?? original.suggestion, 4)
      : null;
    if (replacement) {
      replacement.className = "thread-replacement";
      replacement.readOnly = applied;
    }
    message.required = !hasSuggestion;
    message.oninput = () => {
      storage.write({ body: message.value, replacement: replacement?.value });
    };
    if (replacement) replacement.oninput = message.oninput;
    const close = () => {
      storage.write(null);
      form.remove();
      target.editor = null;
      target.message.hidden = target.edit.hidden = false;
      target.edit.focus();
    };
    submitForm(form, hasSuggestion ? "Save suggestion" : "Save comment", async () => {
      const code = replacement?.value;
      if (replacement && !applied) validateReplacement(original, code);
      message.readOnly = true;
      if (replacement) replacement.readOnly = true;
      try {
        await current.saveComment(original, message.value, code);
        close();
      } finally {
        message.readOnly = false;
        if (replacement) replacement.readOnly = applied;
      }
    }, close);
    target.editor = form;
    target.message.hidden = target.edit.hidden = true;
    target.message.after(form);
    message.focus();
  }

  function show(thread) {
    container.hidden = !thread;
    if (!thread) {
      container.replaceChildren();
      current = view = undefined;
      return;
    }
    const previous = current;
    const { note } = thread;
    current = thread;
    const switched = previous?.editKey !== thread.editKey;
    if (switched) {
      const heading = el("h2");
      const meta = el("p", null, "thread-meta");
      const header = el("header", null, "thread-header");
      header.append(heading, meta);
      const code = el("div", null, "thread-code");
      const conversation = el("div", null, "thread-conversation");
      const edit = button("Edit comment", editComment);
      const message = el("p", null, "thread-message");
      const replies = el("div", null, "thread-replies");
      const composer = el("form", null, "thread-form thread-composer");
      const reply = replyFields(composer, thread.replyKey, {
        label: note.author ? "Reply to " + note.author : "Reply to thread",
      });
      reply.name.required = reply.message.required = true;
      const actions = submitForm(composer, "Post reply", async () => {
        await reply.submit(current.saveReply);
        reply.message.focus();
      });
      actions.prepend(reply.name.closest("label"));
      conversation.append(edit, message, replies, composer);
      const content = el("div", null, "thread-content");
      content.append(code, conversation);
      container.replaceChildren(header, content);
      container.scrollTop = 0;
      view = { heading, meta, code, edit, message, replies, reply };
    }
    if (switched || previous.note.path !== note.path)
      view.heading.textContent = labelPath(note.path);
    if (switched || spans(previous.note) !== spans(note))
      view.meta.textContent = [note.author, spans(note), "Thread #" + note.id].filter(Boolean).join(" · ");
    if (switched || previous.note.body !== note.body)
      view.message.textContent = note.body || (note.suggestion != null ? "Suggested change" : "");
    if (switched || previous.note.suggestion !== note.suggestion ||
        Boolean(previous.note.applied_location) !== Boolean(note.applied_location) ||
        previous.note.excerpt !== note.excerpt) {
      const context = note.excerpt
        ? codeExcerpt("Selected code", note.excerpt, "Saved with this comment")
        : el("p", "Whole-file comment", "thread-meta");
      view.code.replaceChildren(context);
      if (typeof note.suggestion === "string") {
        view.code.append(codeExcerpt("Proposed replacement", note.suggestion || "Delete selected lines",
          note.applied_location ? "Applied to working file" : undefined));
      }
    }
    if (switched ||
        JSON.stringify(previous.note.replies) !== JSON.stringify(note.replies)) {
      view.replies.replaceChildren();
      appendReplies(view.replies, note, thread.onReplyAction, focusReply);
    }
  }

  return { show, editComment, focusReply };
}
