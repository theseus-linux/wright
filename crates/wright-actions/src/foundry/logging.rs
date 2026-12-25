//! Stage verb helpers for forge-flow CLI output (ADR-0068).

/// Verb label for the start of a pipeline stage.
pub fn stage_verb(stage_name: &str) -> &'static str {
    match stage_name {
        "fetch" => "Fetching",
        "verify" => "Verifying",
        "extract" => "Extracting",
        "prepare" => "Preparing",
        "configure" => "Configuring",
        "compile" => "Compiling",
        "check" => "Checking",
        "staging" => "Staging",
        _ => "Running",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_verb_maps_builtin_stages() {
        assert_eq!(stage_verb("prepare"), "Preparing");
        assert_eq!(stage_verb("compile"), "Compiling");
        assert_eq!(stage_verb("check"), "Checking");
        assert_eq!(stage_verb("staging"), "Staging");
        assert_eq!(stage_verb("fetch"), "Fetching");
        assert_eq!(stage_verb("custom"), "Running");
    }
}
