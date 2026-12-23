//! The skills in reach of a workspace: folders with a `SKILL.md` that says how to do one kind
//! of task. Nanocode finds them but tells its agents nothing, so Armada lists them before a
//! prompt (see [`crate::agents::brief`]). Antigravity's `agy` finds them by itself.

use std::path::Path;

use armada_proto::SkillSummary;
use nanocode_home::{AgentHome, Scope, SkillEntry};

/// How a [`listing`] starts.
pub(crate) const PREFIX: &str = "## Skills\n";

/// The longest description a listing has, in chars, as in Claude Code.
const DESCRIPTION_MAX: usize = 1_536;
/// About how long a listing's skills get, in bytes, before their descriptions are cut.
const LISTING_MAX: usize = 8_000;

fn find(workspace: &Path) -> Vec<SkillEntry> {
    AgentHome::from_env().map_or_else(
        |_| Vec::new(),
        |home| home.skills_for(&home.project(workspace)).skills,
    )
}

pub fn discover_skills(workspace: &Path) -> Vec<SkillSummary> {
    find(workspace)
        .into_iter()
        .map(|entry| SkillSummary {
            name: entry.name,
            scope: match entry.root.scope {
                Scope::Project => "project".into(),
                Scope::User => "user".into(),
            },
            path: entry.skill_md.display().to_string(),
        })
        .collect()
}

/// What an agent in `workspace` is told about its skills, or `None` without any. The same
/// skills give the same text, so that it's only sent again when they change. Reads files.
pub(crate) fn listing(workspace: &Path) -> Option<String> {
    let skills = find(workspace).into_iter().filter_map(|entry| {
        let about = About::read(&std::fs::read_to_string(&entry.skill_md).ok()?);
        (!about.hidden).then(|| Listed {
            name: entry.name,
            description: about.description,
            file: entry.skill_md.display().to_string(),
        })
    });
    render(&skills.collect::<Vec<_>>())
}

struct Listed {
    name: String,
    description: String,
    file: String,
}

fn render(skills: &[Listed]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let lines = |longest: usize| -> String {
        let line = |skill: &Listed| {
            let (name, file) = (&skill.name, &skill.file);
            match shortened(&skill.description, longest).as_str() {
                "" => format!("- {name} (file: {file})\n"),
                about => format!("- {name}: {about} (file: {file})\n"),
            }
        };
        skills.iter().map(line).collect()
    };
    // Too long, every description gets shorter, so that no skill goes missing.
    let mut longest = DESCRIPTION_MAX;
    let mut listed = lines(longest);
    while listed.len() > LISTING_MAX && longest > 0 {
        longest = if longest > 40 { longest / 2 } else { 0 };
        listed = lines(longest);
    }
    Some(format!(
        "{PREFIX}\
A skill is a folder of instructions for one kind of task, in a `SKILL.md` file. These are the \
skills available now; this list replaces any earlier one in this conversation.
### Available skills
{listed}\
### How to use them
- When the user names a skill, or the task clearly matches a skill's description, read its whole \
`SKILL.md` before you start. A keyword in common is not enough.
- Paths in a `SKILL.md` are relative to its folder. Of the files it points to, read only those \
you need.
- The user's instructions come before a skill's.
- Subagents you start don't see this list: give them the path of any skill they need."
    ))
}

/// The start of `text`, at most `longest` chars.
fn shortened(text: &str, longest: usize) -> String {
    match text.char_indices().nth(longest) {
        None => text.to_owned(),
        Some(_) if longest == 0 => String::new(),
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
    }
}

/// What a `SKILL.md` says of itself, in the YAML between its first two `---` lines.
#[derive(Debug, Default, PartialEq, Eq)]
struct About {
    /// On one line.
    description: String,
    /// Only for the user to start (`disable-model-invocation`).
    hidden: bool,
}

impl About {
    fn read(file: &str) -> Self {
        let mut about = Self::default();
        let mut lines = file.trim_start_matches('\u{feff}').lines().peekable();
        if lines.next().map(str::trim_end) != Some("---") {
            return about;
        }
        while let Some(line) = lines.next().filter(|line| line.trim_end() != "---") {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            // Lines indented under a key go on with its value.
            let mut value = value.trim().to_owned();
            while let Some(more) =
                lines.next_if(|l| l.trim().is_empty() || l.starts_with([' ', '\t']))
            {
                value.push(' ');
                value.push_str(more.trim());
            }
            match key {
                "description" => about.description = scalar(&value),
                "disable-model-invocation" => about.hidden = scalar(&value) == "true",
                _ => {}
            }
        }
        about
    }
}

/// A YAML string on one line: plain, quoted, or a block (`>-`, `|`) whose lines were joined.
fn scalar(value: &str) -> String {
    let value = value.trim();
    let text = if let Some(quoted) = value.strip_prefix('"') {
        let end = quoted.rfind('"').unwrap_or(quoted.len());
        quoted[..end].replace("\\\"", "\"").replace("\\n", " ")
    } else if let Some(quoted) = value.strip_prefix('\'') {
        let end = quoted.rfind('\'').unwrap_or(quoted.len());
        quoted[..end].replace("''", "'")
    } else if value.starts_with(['>', '|']) {
        let (_, block) = value.split_once(' ').unwrap_or_default();
        block.to_owned()
    } else {
        let end = value.find(" #").unwrap_or(value.len());
        value[..end].to_owned()
    };
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_is_read_as_people_write_it() {
        let description =
            |yaml: &str| About::read(&format!("---\n{yaml}\n---\n# Body")).description;
        assert_eq!(
            description("name: a\ndescription: Does a: well."),
            "Does a: well."
        );
        assert_eq!(description("description: Does a. # for now"), "Does a.");
        assert_eq!(
            description("description: >-\n  Does a,\n  and b.\n\n  Then c.\nlicense: MIT"),
            "Does a, and b. Then c."
        );
        assert_eq!(description("description: |\n  One.\n  Two."), "One. Two.");
        assert_eq!(description("description: >\n  Folded."), "Folded.");
        assert_eq!(
            description(r#"description: "Says \"hi\": now.""#),
            r#"Says "hi": now."#
        );
        assert_eq!(description("description: 'It''s fine.'"), "It's fine.");
        assert_eq!(
            description("description: Goes on\n  below."),
            "Goes on below."
        );
        // Another key's nested one isn't the skill's.
        assert_eq!(description("metadata:\n  description: no\nname: a"), "");
        assert_eq!(
            About::read("# No front matter\ndescription: no"),
            About::default()
        );
        assert!(About::read("---\ndisable-model-invocation: true\n---").hidden);
        assert!(!About::read("---\ndisable-model-invocation: false\n---").hidden);
    }

    fn skill(name: &str, description: &str) -> Listed {
        Listed {
            name: name.into(),
            description: description.into(),
            file: format!("/s/{name}/SKILL.md"),
        }
    }

    #[test]
    fn a_listing_names_every_skill_however_many() {
        assert_eq!(render(&[]), None);
        let one = render(&[skill("a", "Does a."), skill("b", "")]).unwrap();
        assert!(one.starts_with(PREFIX));
        assert!(one.contains("\n- a: Does a. (file: /s/a/SKILL.md)\n- b (file: /s/b/SKILL.md)\n"));

        let many: Vec<_> = (0..60)
            .map(|n| skill(&format!("skill-{n}"), &"é long story. ".repeat(100)))
            .collect();
        let listing = render(&many).unwrap();
        assert!(listing.len() < LISTING_MAX + 1_500, "{}", listing.len());
        assert!((0..60).all(|n| listing.contains(&format!("/s/skill-{n}/SKILL.md"))));
        assert!(listing.contains('…'), "cut rather than dropped");
        assert_eq!(render(&many).unwrap(), listing);
    }

    #[test]
    fn a_workspaces_own_skills_are_listed() {
        let root = std::env::temp_dir().join(format!("armada-skills-{}", armada_proto::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        // macOS links its temporary folder.
        let root = root.canonicalize().unwrap();
        let dir = |name: &str| root.join(".agents/skills").join(name);
        for (name, extra) in [("shown", ""), ("mine", "disable-model-invocation: true\n")] {
            std::fs::create_dir_all(dir(name)).unwrap();
            let file = format!("---\ndescription: About {name}.\n{extra}---\n");
            std::fs::write(dir(name).join("SKILL.md"), file).unwrap();
        }
        let listing = listing(&root).unwrap();
        let line = format!(
            "- shown: About shown. (file: {})\n",
            dir("shown").join("SKILL.md").display()
        );
        assert!(listing.contains(&line), "{listing}");
        assert!(!listing.contains("About mine"), "only the user starts it");
        let _ = std::fs::remove_dir_all(&root);
    }
}
