//! The collaboration mode of one run.
//!
//! SpecLM is the default. Workers build on each other's unfinished drafts; the
//! board records which version of each file a worker holds, delivers later
//! versions after the worker's tool calls, and merges them on import. Classic
//! is DeLM as released before SpecLM: workers exchange whole files, and an
//! import that would replace local edits is refused.

use serde::{Deserialize, Serialize};

/// Selects classic DeLM when it is the first word after the run command.
const CLASSIC_FLAG: &str = "--classic";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    SpecLm,
    Classic,
}

impl Mode {
    /// Split the text that follows a run command into the mode and the task.
    /// The flag counts only as the first word; elsewhere it is task text.
    pub fn split(arguments: &str) -> (Mode, &str) {
        let text = arguments.trim_start();
        match text.strip_prefix(CLASSIC_FLAG) {
            Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
                (Mode::Classic, rest.trim_start())
            }
            _ => (Mode::SpecLm, text),
        }
    }

    /// The mode of a saved run that recorded none. Every such run was written
    /// before SpecLM existed and ran classic DeLM.
    pub fn before_speclm() -> Mode {
        Mode::Classic
    }

    /// The collaboration instructions both workers receive.
    pub fn worker_policy(self) -> &'static str {
        match self {
            Mode::SpecLm => include_str!("../plugin/worker.md"),
            Mode::Classic => include_str!("../plugin/worker-classic.md"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::SpecLm => "speclm",
            Mode::Classic => "classic",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speclm_is_the_default_and_classic_needs_the_leading_flag() {
        assert_eq!(
            Mode::split("build a parser"),
            (Mode::SpecLm, "build a parser")
        );
        assert_eq!(
            Mode::split("--classic build a parser"),
            (Mode::Classic, "build a parser")
        );
        assert_eq!(
            Mode::split("  --classic\n\tbuild a parser"),
            (Mode::Classic, "build a parser")
        );
    }

    #[test]
    fn the_flag_elsewhere_or_as_a_prefix_of_another_word_is_task_text() {
        assert_eq!(
            Mode::split("build --classic parser"),
            (Mode::SpecLm, "build --classic parser")
        );
        assert_eq!(
            Mode::split("--classical music player"),
            (Mode::SpecLm, "--classical music player")
        );
    }

    #[test]
    fn the_flag_alone_leaves_no_task() {
        assert_eq!(Mode::split("--classic"), (Mode::Classic, ""));
        assert_eq!(Mode::split("--classic   "), (Mode::Classic, ""));
    }

    #[test]
    fn modes_serialize_as_lowercase_names_and_have_distinct_policies() {
        assert_eq!(serde_json::to_string(&Mode::SpecLm).unwrap(), "\"speclm\"");
        assert_eq!(
            serde_json::to_string(&Mode::Classic).unwrap(),
            "\"classic\""
        );
        assert_eq!(Mode::SpecLm.as_str(), "speclm");
        assert_eq!(Mode::Classic.as_str(), "classic");
        assert_ne!(Mode::SpecLm.worker_policy(), Mode::Classic.worker_policy());
    }
}
