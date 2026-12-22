//! The card above the composer that shows the thread's subagents: a line for each with how
//! long it has worked and the tokens it used, which opens to its task and latest steps. Once
//! they're all done it folds to one line, and the next prompt clears it.

use jarvis_proto::{MessagePart, Subagent, SubagentState, ThreadSnapshot, TokenUse, ToolState};
use rune::{El, ScrollSpec, col, row, spacer, text};
use rune_kit::{Collapsible, ControlSize, Kit};

use crate::theme::glyph;
use crate::{AppState, format_tokens, transcript};

/// Height cap of the lines before they scroll.
const LIST_MAX_H: f32 = 264.0;
/// How many of its latest steps an opened subagent shows.
const STEPS_SHOWN: usize = 6;
/// The part index a subagent's line keeps its open state under (see
/// [`AppState::toggle_part`]).
const DETAILS: usize = 0;

impl AppState {
    /// Whether the lines of `thread`'s subagents show, rather than only their summary.
    fn subagents_open(&self, thread: &ThreadSnapshot) -> bool {
        if thread.subagents_active() {
            !self.fold_working_subagents
        } else {
            self.show_finished_subagents
        }
    }

    /// Folds or opens the shown thread's subagents (Ctrl+S). How it leaves them while they
    /// work and once they're done is remembered apart.
    pub(crate) fn toggle_subagents(&mut self) {
        let Some(thread) = self.current_thread() else {
            return;
        };
        match &thread.subagents[..] {
            [] => {}
            // A single one has no summary over it.
            [only] => {
                let id = only.id.clone();
                self.toggle_part(&id, DETAILS);
            }
            _ if thread.subagents_active() => {
                self.fold_working_subagents = !self.fold_working_subagents;
            }
            _ => self.show_finished_subagents = !self.show_finished_subagents,
        }
    }
}

/// The card, when `thread` has subagents to show.
pub(crate) fn card(s: &AppState, thread: &ThreadSnapshot, k: &Kit) -> Option<El> {
    let subagents = &thread.subagents;
    if subagents.is_empty() {
        return None;
    }
    let single = subagents.len() == 1;
    let open = single || s.subagents_open(thread);
    let summary = (!single).then(|| {
        let title = summary(subagents, s.now, k);
        Collapsible::new("Subagents", open)
            .key("subagents-summary")
            .control_size(ControlSize::Large)
            .grow_header()
            .arrow_always()
            .arrow_end()
            .arrow_glyph(glyph::DISCLOSE)
            .hover_fill(k.c.surface_hover)
            .title_with(move |_, _| title)
            .on_toggle(AppState::toggle_subagents)
            .build(k)
    });
    let lines = open.then(|| {
        col()
            .key("subagents-list")
            .w_full()
            .max_h(LIST_MAX_H)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .children(subagents.iter().map(|subagent| line(s, subagent, k)))
    });
    Some(
        col()
            .key("subagents")
            .role("group")
            .label("Subagents")
            .w_full()
            .max_w(740.0)
            .mb(6.0)
            .px(12.0)
            .py(4.0)
            .radius(12.0)
            .border(1.0, k.c.border_weak)
            .children(summary)
            .children(lines),
    )
}

/// "2 of 3 subagents working", then the longest time and all their tokens.
fn summary(subagents: &[Subagent], now: u64, k: &Kit) -> El {
    let count = subagents.len();
    let active = subagents.iter().filter(|s| s.state.is_active()).count();
    let failed = subagents
        .iter()
        .filter(|s| s.state == SubagentState::Failed)
        .count();
    let (state, label) = match active {
        0 if failed == count => (ToolState::Failed, format!("{count} subagents failed")),
        0 => (ToolState::Completed, format!("{count} subagents done")),
        n if n == count => (ToolState::Running, format!("{count} subagents working")),
        n => (
            ToolState::Running,
            format!("{n} of {count} subagents working"),
        ),
    };
    let longest = subagents.iter().map(|s| s.elapsed(now)).max().unwrap_or(0);
    let tokens = subagents
        .iter()
        .fold(TokenUse::default(), |sum, s| TokenUse {
            input: sum.input + s.tokens.input,
            cached: sum.cached + s.tokens.cached,
            output: sum.output + s.tokens.output,
        });
    let title = row()
        .gap(6.0)
        .center_y()
        .child(text(label).font(k.ty.ui).color(k.c.text_base))
        .children((failed > 0 && failed < count).then(|| {
            text(format!("· {failed} failed"))
                .font(k.ty.ui)
                .color(k.c.danger.fg)
        }));
    with_figures(
        transcript::marked(Some(state), title, k),
        Some(longest),
        tokens,
        k,
    )
}

/// `title` with a time and a token count in columns at the right.
fn with_figures(title: El, secs: Option<u64>, tokens: TokenUse, k: &Kit) -> El {
    let used = usize::try_from(tokens.used()).unwrap_or(usize::MAX);
    let count = |n: u64| format_tokens(usize::try_from(n).unwrap_or(usize::MAX));
    let figure = |label: String, width: f32| {
        row()
            .min_w(width)
            .justify_end()
            .child(text(label).font(k.ty.ui).color(k.c.text_faint))
    };
    row()
        .w_full()
        .shrink()
        .min_w(0.0)
        .gap(8.0)
        .center_y()
        .child(title)
        .child(spacer())
        .children(secs.map(|secs| figure(transcript::format_elapsed(secs), 48.0)))
        .child(
            figure(format!("{} tokens", format_tokens(used)), 88.0).help(format!(
                "{} new input and {} output. {} more were read again from the cache.",
                count(tokens.input),
                count(tokens.output),
                count(tokens.cached),
            )),
        )
}

/// One subagent: its role and task, and opened, what it's been doing.
fn line(s: &AppState, subagent: &Subagent, k: &Kit) -> El {
    let c = &k.c;
    let mark = match subagent.state {
        SubagentState::Waiting => None,
        SubagentState::Working => Some(ToolState::Running),
        SubagentState::Finished => Some(ToolState::Completed),
        SubagentState::Failed => Some(ToolState::Failed),
        SubagentState::Stopped => Some(ToolState::Stopped),
    };
    let open = s
        .open_parts
        .get(&subagent.id)
        .is_some_and(|open| open.contains(&DETAILS));
    let role = if subagent.role.trim().is_empty() {
        "Subagent"
    } else {
        subagent.role.trim()
    };
    let task = subagent.task.split_whitespace().collect::<Vec<_>>();
    let title = row()
        .gap(6.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .child(text(role.to_owned()).font(k.ty.ui).color(c.text_base))
        .child(
            text(task.join(" "))
                .font(k.ty.ui)
                .color(c.text_muted)
                .truncate_fade(),
        );
    let waiting = subagent.state == SubagentState::Waiting && subagent.worked_secs == 0;
    let title = with_figures(
        transcript::marked(mark, title, k),
        (!waiting).then(|| subagent.elapsed(s.now)),
        subagent.tokens,
        k,
    );
    let mut line = transcript::disclosure(
        &subagent.id,
        DETAILS,
        open,
        format!("Subagent {}: {role}", subagent.number),
        title,
        k,
    )
    .arrow_end();
    if open {
        line = line.child(details(s, subagent, k));
    }
    line.build(k)
}

/// Its whole task, which model runs it, its latest steps and its answer.
fn details(s: &AppState, subagent: &Subagent, k: &Kit) -> El {
    let c = &k.c;
    let mut facts = vec![format!("Subagent {}", subagent.number)];
    if let Some(parent) = subagent.parent {
        facts.push(format!("started by subagent {parent}"));
    }
    if let (Some(harness), Some(model)) = (subagent.harness, &subagent.model) {
        facts.push(s.model_display_name(harness, model));
    }
    match subagent.tool_calls {
        0 => {}
        1 => facts.push("1 tool call".into()),
        n => facts.push(format!("{n} tool calls")),
    }
    let latest = subagent.steps.len().saturating_sub(STEPS_SHOWN);
    let steps = subagent.steps[latest..].iter().filter_map(|step| {
        Some(match step {
            MessagePart::Tool(tool) => transcript::tool_line(tool, k),
            // The answer below says it again.
            MessagePart::Text { text } if subagent.answer.as_deref() == Some(text) => return None,
            MessagePart::Text { text } | MessagePart::Reasoning { text } => prose(text, 3, k),
            MessagePart::Error { message } => prose(message, 3, k).color(c.danger.fg),
        })
    });
    let answer = subagent.answer.as_ref().map(|answer| {
        let color = if subagent.state == SubagentState::Failed {
            c.danger.fg
        } else {
            c.text_base
        };
        prose(answer, 8, k).color(color)
    });
    col()
        .w_full()
        .pl(22.0)
        .pb(8.0)
        .gap(2.0)
        .child(prose(&subagent.task, 6, k))
        .child(
            text(facts.join(" · "))
                .font(k.ty.small)
                .color(c.text_faint)
                .truncate(),
        )
        .children(steps)
        .children(answer)
}

fn prose(words: &str, lines: usize, k: &Kit) -> El {
    text(words.trim().to_owned())
        .font(k.ty.ui)
        .color(k.c.text_muted)
        .wrap()
        .max_lines(lines)
        .selectable(true)
}
