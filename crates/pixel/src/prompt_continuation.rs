// SPDX-FileCopyrightText: The Pixel contributors
// SPDX-License-Identifier: MIT

//! Which prompts are continuations rather than tasks: acknowledgements,
//! greetings, short answers to what the agent proposed and the envelopes a harness submits on the user's behalf. The
//! per-prompt evidence brief skips them.

/// Trivial continuations that are almost certainly not new tasks, and
/// harness envelopes (see [`is_harness_envelope`]), which are not the user's.
pub(crate) fn is_trivial_continuation(prompt: &str) -> bool {
    if is_harness_envelope(prompt) {
        return true;
    }
    let trimmed = user_request(prompt)
        .trim()
        .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '!' | '?'))
        .to_lowercase();
    if trimmed.is_empty() {
        return true;
    }
    // Only whole turns. A symbol, path or instruction after the phrase
    // must still reach retrieval. Preserve identifiers such as NextSteps.
    if matches!(
        trimmed.as_str(),
        "next steps"
            | "what are the next steps"
            | "what's next"
            | "what’s next"
            | "what next"
            | "do what you have to do"
            | "keep going"
            | "continue please"
            | "please continue"
            | "et maintenant"
            | "et ensuite"
            | "prochaines étapes"
            | "quelle est la suite"
            | "vas-y"
            | "fais le nécessaire"
    ) {
        return true;
    }
    let words = trimmed.split_whitespace().count();
    if words <= 3 {
        // Single-word or common short affirmative/acknowledgment phrases
        if matches!(
            trimmed.as_str(),
            "yes"
                | "hi"
                | "hello"
                | "hey"
                | "good morning"
                | "good afternoon"
                | "good evening"
                | "y"
                | "no"
                | "n"
                | "ok"
                | "okay"
                | "continue"
                | "go"
                | "proceed"
                | "thanks"
                | "thank you"
                | "done"
                | "next"
                | "sure"
                | "correct"
                | "right"
                | "exactly"
                | "yep"
                | "yeah"
                | "nope"
                | "fine"
                | "good"
                | "great"
                | "perfect"
                | "looks good"
                | "lgtm"
                | "go ahead"
                | "sounds good"
                | "do it"
                | "ship it"
                | "go for it"
                | "proceed with that"
                | "all good"
        ) {
            return true;
        }
    }
    answers_the_agent(user_request(prompt).trim())
}

/// The most words of an answer that opens with an agreement or a refusal.
/// A longer one says something of its own ("oui, et ajoute un cache au
/// daemon").
const ANSWER_WORDS: usize = 5;

/// The most words of a message whose object is a pronoun joined to its verb.
const PRONOUN_WORDS: usize = 4;

/// Words that open an answer whatever follows them.
const AGREEMENTS: &[&str] = &["oui", "yes", "yep", "yeah"];

/// Words that open an answer only before a punctuation mark: `no color
/// output` and `ok status` are about the code. `go` and `vas-y` are left out:
/// what follows them is a new order (`vas-y, corrige auth`).
const AGREEMENTS_BEFORE_A_STOP: &[&str] = &["non", "no", "nope", "ok", "okay", "d'accord"];

/// The pronouns French joins to an imperative (`publie-les`, `mets-la`).
const JOINED_PRONOUNS: &[&str] = &["le", "la", "les", "lui", "leur"];

/// Whether `typed` is a short answer to what the agent just proposed: an
/// agreement or a refusal and a few words (`Oui, publie-les`, `Yes, merge
/// it`), or an order whose object is a pronoun (`Garde-les`). What it is about
/// was said in the session, so its own words place nothing in the repository
/// and the brief they get is about other code. The form decides, never the
/// length alone: `corrige l'export en svg` is as short and is a task. A word
/// shaped like code keeps the message a task (`Oui, GraphStore`).
fn answers_the_agent(typed: &str) -> bool {
    let words: Vec<&str> = typed.split_whitespace().collect();
    if words.len() > ANSWER_WORDS || words.iter().any(|word| is_code_shaped(word)) {
        return false;
    }
    let Some(first) = words.first() else {
        return false;
    };
    let opening = plain(first);
    let stopped = first.ends_with([',', '.', ';', ':', '!'])
        || words
            .get(1)
            .is_some_and(|word| !word.contains(char::is_alphanumeric));
    if AGREEMENTS.contains(&opening.as_str())
        || (stopped && AGREEMENTS_BEFORE_A_STOP.contains(&opening.as_str()))
    {
        return true;
    }
    words.len() <= PRONOUN_WORDS
        && opening
            .rsplit_once('-')
            .is_some_and(|(verb, pronoun)| !verb.is_empty() && JOINED_PRONOUNS.contains(&pronoun))
}

/// `word` in lower case, with a straight apostrophe and no punctuation around.
fn plain(word: &str) -> String {
    word.replace('’', "'")
        .trim_matches(|ch: char| !ch.is_alphanumeric())
        .to_lowercase()
}

/// Whether `word` can only be read as code: a quoted name, a path, a name with
/// a dot or an underscore between letters, or one that changes case inside.
fn is_code_shaped(word: &str) -> bool {
    let word = word.trim_end_matches(['.', ',', ';', ':', '!', '?']);
    let chars: Vec<char> = word.chars().collect();
    word.contains(['`', '_', '/', '(', '@'])
        || word.contains("::")
        || chars.windows(2).any(|pair| {
            (pair[0].is_lowercase() && pair[1].is_uppercase())
                || (pair[0] == '.' && pair[1].is_alphabetic())
        })
}

/// The headings Codex's IDE extension writes above what the user typed,
/// after its own listing of the attached files (`# Files mentioned by the
/// user:`, one `## <name>: <path>` per image).
const CODEX_REQUEST_HEADINGS: [&str; 2] = ["## My request:", "## My request for Codex:"];

/// The note the Claude desktop app writes under a prompt once the session has
/// shown a widget: it names the widget's tool and asks for its `tool_name`,
/// two names of the app's that were searched for in the user's repository.
const WIDGET_HINT_OPEN: &str = "<widget_context_hint>";
const WIDGET_HINT_CLOSE: &str = "</widget_context_hint>";

/// `prompt` without the widget note that ends it. One quoted earlier in the
/// text is the user's.
fn before_widget_hint(prompt: &str) -> &str {
    prompt
        .trim_end()
        .strip_suffix(WIDGET_HINT_CLOSE)
        .and_then(|body| body.rfind(WIDGET_HINT_OPEN))
        .map_or(prompt, |start| prompt[..start].trim_end())
}

/// The part of `prompt` the user typed: what precedes the widget note the
/// desktop app ends it with, what follows the reminders the same app puts in
/// front of it, then what follows the first line that is a
/// Codex request heading. `## My request:\ngo next` is the acknowledgement
/// `go next`, not a prompt about a request (#1032), and a reminder that names
/// pull requests and sessions is no part of the question under it.
pub(crate) fn user_request(prompt: &str) -> &str {
    let prompt = before_widget_hint(after_reminders(prompt).unwrap_or(prompt));
    let mut offset = 0;
    for line in prompt.split_inclusive('\n') {
        offset += line.len();
        if CODEX_REQUEST_HEADINGS.contains(&line.trim()) {
            return &prompt[offset..];
        }
    }
    prompt
}

/// Left open: Claude Code also writes `<system-reminder id="…">`.
const SYSTEM_REMINDER_OPEN: &str = "<system-reminder";
const SYSTEM_REMINDER_CLOSE: &str = "</system-reminder>";

/// `prompt` without the `<system-reminder>` blocks that open it, as given when
/// none does; `None` when one never closes.
fn after_reminders(prompt: &str) -> Option<&str> {
    let mut rest = prompt;
    while let Some(after) = rest
        .trim_start()
        .strip_prefix(SYSTEM_REMINDER_OPEN)
        .filter(|after| after.starts_with(['>', ' ']))
    {
        let end = after.find(SYSTEM_REMINDER_CLOSE)?;
        rest = after[end + SYSTEM_REMINDER_CLOSE.len()..].trim_start();
    }
    Some(rest)
}

/// A prompt the harness submitted on the user's behalf: a background-task
/// `<task-notification>`, a slash-command or local-command wrapper, one of
/// Codex's `<realtime_delegation>` and `<send_user_message_question_reply>`
/// envelopes, a message from another Claude agent or session, or nothing but
/// `<system-reminder>` blocks. It must neither
/// rewrite the task packet nor open a boundary. Only the opening counts (after
/// any leading reminders), so a human prompt that quotes an envelope mid-text
/// is still a prompt; the prefixes are recall's, so both classifiers agree.
fn is_harness_envelope(prompt: &str) -> bool {
    let Some(rest) = after_reminders(prompt).map(str::trim_start) else {
        return true;
    };
    rest.is_empty()
        || pixel_recall::intent::ORCHESTRATOR_PREFIXES
            .iter()
            .any(|prefix| rest.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trivial_continuations_detected() {
        assert!(is_trivial_continuation("yes"));
        assert!(is_trivial_continuation("OK"));
        assert!(is_trivial_continuation("  continue  "));
        assert!(is_trivial_continuation("thanks"));
        assert!(is_trivial_continuation("thank you"));
        assert!(is_trivial_continuation("looks good"));
        assert!(is_trivial_continuation("lgtm"));
        assert!(is_trivial_continuation("go ahead"));
        assert!(is_trivial_continuation("sounds good"));
        assert!(is_trivial_continuation("ship it"));
        assert!(is_trivial_continuation(""));
    }

    /// What "les" or "it" names was said in the session: the words left place
    /// nothing, and the brief they got quoted code about something else.
    #[test]
    fn an_answer_to_the_agent_should_skip_evidence() {
        for answer in [
            "Oui, publie-les",
            "Oui, corrige l'export",
            "Oui vas y continue",
            "Oui, trie-les et implemente les",
            "Yes, merge #374",
            "Yes, validate 1.0.5",
            "yes please rewrite it",
            "Non, plus tard",
            "Ok, lance le lot 2",
            "D’accord, fais comme ça",
            "Garde-les",
            "poste-le sur #4837",
            "Mets-la à jour",
        ] {
            assert!(is_trivial_continuation(answer), "{answer}");
            assert!(is_trivial_continuation(&format!(
                "<system-reminder>\nA note.\n</system-reminder>\n\n{answer}"
            )));
        }
    }

    /// As short as an answer, but each says itself what it is about.
    #[test]
    fn a_short_task_should_keep_its_evidence() {
        for task in [
            "corrige l'export en svg",
            "how are cookies merged",
            "add a retry option",
            "no color output on windows",
            "go modules cache is stale",
            "ok status never returned",
            "non ascii paths crash",
            "go, fix auth",
            "Oui, GraphStore",
            "Oui, corrige `watch_ready`",
            "Yes, fix src/parser.rs",
            "Yes, drop graph.db first",
            "Oui, et ajoute un cache au daemon",
            "Range-les par date de création",
            "auto-merge the lockfile",
            "là-bas la sélection saute",
            "-la",
        ] {
            assert!(!is_trivial_continuation(task), "{task}");
        }
    }

    #[test]
    fn standalone_followups_should_skip_evidence_but_keep_explicit_tasks() {
        for phrase in [
            "Next steps ?",
            "what are the next steps?",
            "What’s next?!",
            "What's next",
            "What next",
            "Do what you have to do",
            "keep going",
            "continue please",
            "please continue",
            "et maintenant ?",
            "et ensuite",
            "prochaines étapes",
            "quelle est la suite ?",
            "vas-y !",
            "Fais le nécessaire.",
            "OK ?",
        ] {
            assert!(is_trivial_continuation(phrase), "{phrase}");
            assert!(is_trivial_continuation(&format!(
                "## My request:\n{phrase}"
            )));
            assert!(!is_trivial_continuation(&format!("{phrase}\nFix auth.rs")));
        }
        for task in [
            "NextSteps",
            "next_steps()",
            "next steps for deploy.rb?",
            "continue debugging",
            "Fais le nécessaire dans config.rb",
            "vas-y, corrige auth",
        ] {
            assert!(!is_trivial_continuation(task), "{task}");
        }
    }

    #[test]
    fn non_trivial_prompts_not_flagged() {
        assert!(!is_trivial_continuation("now let's set up docker"));
        assert!(!is_trivial_continuation("fix the login bug"));
        assert!(!is_trivial_continuation(
            "can you also add tests for the auth module"
        ));
    }

    const TASK_NOTIFICATION: &str = "<task-notification>\n<task-id>b1f0c2</task-id>\n<status>completed</status>\n<summary>Agent \"fix auth\" completed</summary>\n</task-notification>";

    #[test]
    fn harness_envelopes_are_continuations() {
        for prompt in [
            TASK_NOTIFICATION,
            "  <task-notification><task-id>x</task-id></task-notification>",
            "<system-reminder>ctx</system-reminder>",
            "<system-reminder>a</system-reminder>\n<system-reminder>b</system-reminder>\n",
            "<system-reminder>unterminated",
            "<side-sessions-event>None of the sessions you started is working now</side-sessions-event>",
            "<system-reminder>ctx</system-reminder><task-notification>done</task-notification>",
            "<command-name>/clear</command-name>",
            "<command-message>review</command-message>",
            "<local-command-caveat>Caveat: generated locally</local-command-caveat>",
            "<local-command-stdout>ok</local-command-stdout>",
            "<realtime_delegation><input>where is x</input></realtime_delegation>",
            "<send_user_message_question_reply>[]</send_user_message_question_reply>",
        ] {
            assert!(is_harness_envelope(prompt), "{prompt}");
            assert!(is_trivial_continuation(prompt), "{prompt}");
        }
    }

    /// Codex's two envelopes, with an identifier in the body that would make
    /// either one a code-shaped prompt.
    fn codex_envelopes() -> [String; 2] {
        [
            [
                "<realtime_delegation>",
                "  <input>where is fetchUser</input>",
                "</realtime_delegation>",
            ]
            .join("\n"),
            [
                "<send_user_message_question_reply>",
                "[{\"question\":\"where is fetchUser\",\"answer\":\"src/api.rs\"}]",
                "</send_user_message_question_reply>",
            ]
            .join("\n"),
        ]
    }

    #[test]
    fn codex_envelopes_are_continuations_whatever_precedes_them() {
        for envelope in codex_envelopes() {
            for prompt in [
                envelope.clone(),
                format!("  \n{envelope}"),
                format!("<system-reminder>ctx</system-reminder>\n{envelope}"),
                format!(
                    "<system-reminder>a</system-reminder>\n<system-reminder>b</system-reminder>{envelope}"
                ),
            ] {
                assert!(is_harness_envelope(&prompt), "{prompt}");
                assert!(is_trivial_continuation(&prompt), "{prompt}");
            }
        }
        // A tag that carries an attribute is the same envelope.
        for prompt in [
            "<realtime_delegation id=\"rt-1\">x</realtime_delegation>",
            "<send_user_message_question_reply id=\"q-1\">[]</send_user_message_question_reply>",
        ] {
            assert!(is_trivial_continuation(prompt), "{prompt}");
        }
    }

    /// What Claude Code submits when a subagent or another session reports
    /// back, with an identifier in the body that would start a brief.
    #[test]
    fn messages_from_another_agent_are_continuations_whatever_precedes_them() {
        let message =
            "<agent-message from=\"a1\">\nfetchUser is fixed in src/api.rs\n</agent-message>";
        let idle = format!("Another Claude session sent a message:\n{message}");
        let working =
            format!("Another Claude session sent a message while you were working:\n{message}");
        for prompt in [
            message.to_owned(),
            idle,
            working.clone(),
            format!("<system-reminder>ctx</system-reminder>\n{working}"),
            format!(
                "<system-reminder id=\"r1\">a</system-reminder>\n<system-reminder>b</system-reminder>\n{working}"
            ),
            format!("<system-reminder id=\"r1\">\n{working}\n</system-reminder>"),
            "<system-reminder id=\"r1\">unterminated fetchUser".to_owned(),
            "<cross-session-message from=\"s1\" from-name=\"api\">fetchUser</cross-session-message>"
                .to_owned(),
            "<teammate-message teammate_id=\"t1\" color=\"blue\">fetchUser</teammate-message>"
                .to_owned(),
        ] {
            assert!(is_harness_envelope(&prompt), "{prompt}");
            assert!(is_trivial_continuation(&prompt), "{prompt}");
        }
    }

    #[test]
    fn prompts_that_quote_an_envelope_are_still_prompts() {
        for prompt in [
            "fix the hook: `Another Claude session sent a message while you were working:\n<agent-message from=\"a1\">` starts a brief",
            "Another Claude session sent a message: fetchUser is broken, fix it",
            "<system-reminder id=\"r1\">ctx</system-reminder>\nfix the login bug",
            "<system-reminder id=\"r1\">ctx</system-reminder>\nwhy does <agent-message from=\"a1\"> reach fetchUser",
            "<system-reminder-parser> does not render, fix it",
            "fix the hook: a <task-notification> prompt overwrites the task",
            "why does task-notification reach the packet",
            "<system-reminder>ctx</system-reminder>\nfix the login bug",
            "<system-reminder>ctx</system-reminder>fix auth",
            "implement <command-name> parsing",
            "fix the hook: a <realtime_delegation> prompt starts a brief",
            "why does send_user_message_question_reply reach the brief",
            "<system-reminder>ctx</system-reminder>\nwhere is fetchUser, a <realtime_delegation> says",
        ] {
            assert!(!is_harness_envelope(prompt), "{prompt}");
            assert!(!is_trivial_continuation(prompt), "{prompt}");
        }
    }

    #[test]
    fn user_request_should_leave_out_the_reminders_put_in_front_of_it() {
        let reminder = "<system-reminder id=\"r1\">\n`fetchUser` in src/api.rs\n</system-reminder>";
        for (prompt, typed) in [
            (format!("{reminder}\nfix auth\n"), "fix auth\n"),
            (format!("{reminder}\n{reminder}\n\nfix auth"), "fix auth"),
            (format!("{reminder}\n## My request:\nfix auth"), "fix auth"),
            (reminder.to_owned(), ""),
        ] {
            assert_eq!(user_request(&prompt), typed, "{prompt}");
        }
        // Quoted by the user, or another tag: theirs, as typed.
        for prompt in [
            format!("  why does this reach the brief? {reminder}"),
            "<system-reminder-parser>x</system-reminder> fix it".to_owned(),
        ] {
            assert_eq!(user_request(&prompt), prompt);
        }
        assert!(is_trivial_continuation(&format!("{reminder}\nok")));
        assert!(!is_trivial_continuation(&format!("{reminder}\nfix auth")));
    }

    /// The note named `widget_context_hint` and `tool_name`, and up to 25 KB of
    /// brief about them answered a request that named neither.
    #[test]
    fn user_request_should_leave_out_the_widget_note_under_the_prompt() {
        let note = "<widget_context_hint>Interactive widgets in this conversation: \
                    mcp__x__execute_code. To read a widget's current state, call \
                    read_widget_context with the widget's tool_name.</widget_context_hint>";
        let asked = "Fais la carte et la PR pour l'agent";
        assert_eq!(user_request(&format!("{asked}\n\n{note}")), asked);
        assert_eq!(user_request(&format!("{asked}\n{note}\n")), asked);
        assert_eq!(
            user_request(&format!(
                "<system-reminder>\nA note.\n</system-reminder>\n{asked}\n{note}"
            )),
            asked
        );
        assert!(is_trivial_continuation(&format!("ok\n\n{note}")));
        // Quoted by the user, or not the app's whole block: typed text.
        for typed in [
            format!("{note}\nwhere is this note written"),
            "why does </widget_context_hint>".to_string(),
            "where is <widget_context_hint> parsed".to_string(),
        ] {
            assert_eq!(user_request(&typed), typed);
        }
    }

    #[test]
    fn user_request_should_be_the_text_under_the_first_codex_request_heading() {
        assert_eq!(user_request("## My request:\ngo next"), "go next");
        assert_eq!(
            user_request(
                "# Files mentioned by the user:\n## a.png: /tmp/a.png\n## My request for Codex:\nfix auth\n"
            ),
            "fix auth\n"
        );
        // Only the first heading counts: the user's text may quote one.
        assert_eq!(
            user_request("## My request:\nwhy does `## My request:`\nreach the brief"),
            "why does `## My request:`\nreach the brief"
        );
        for prompt in [
            "fix auth",
            "see ## My request: inline",
            "## My requests:\nx",
            "",
        ] {
            assert_eq!(user_request(prompt), prompt, "{prompt:?}");
        }
    }

    #[test]
    fn an_acknowledgement_under_a_codex_request_heading_is_a_continuation() {
        for prompt in [
            "## My request:\nGo ahead",
            "## My request:\nok",
            "## My request:\n",
        ] {
            assert!(is_trivial_continuation(prompt), "{prompt:?}");
        }
        assert!(!is_trivial_continuation(
            "## My request:\nfix the login bug"
        ));
    }

    #[test]
    fn greetings_and_punctuated_continuations_skip_lookup() {
        for prompt in ["Hello!", "hi", "Good morning.", "OK!", "yes."] {
            assert!(is_trivial_continuation(prompt), "{prompt}");
        }
        assert!(!is_trivial_continuation("fix auth"));
    }
}
