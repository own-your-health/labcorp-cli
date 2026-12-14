//! Every command names its login, and nothing picks one silently
//! (medical-common DESIGN.md §1.1). The tests are pk-med-records'; this is
//! labcorp's command table.

use clap::CommandFactory;
use pk_med_records::test_util::commands::{Commands, Needs::*};

fn commands() -> Commands {
    Commands::new(
        env!("CARGO_BIN_EXE_labcorp"),
        labcorp::cli::Cli::command(),
        // The arguments leave only the command's login missing.
        &[
            ("auth login", &["--browser"], Login),
            ("auth status", &[], Login),
            ("auth logout", &[], Login),
            ("auth reset", &[], Nothing),
            ("auth key", &[], Nothing),
            ("patients label", &["--patient", "x", "kid1"], Login),
            ("patients list", &[], Records),
            ("records export", &["--ndjson"], Records),
            ("results list", &[], Records),
            ("results get", &["SYNR00000001"], Records),
            ("documents list", &[], Records),
            ("documents download", &["--all"], Records),
            ("api", &["GET", "/protected/patients/current"], Login),
            ("config path", &[], Nothing),
            ("config show", &[], Nothing),
            ("profiles list", &[], Nothing),
            ("profiles add", &["adult9"], Nothing),
            ("profiles rename", &["adult1", "adult9"], Nothing),
            ("profiles remove", &["adult1"], Nothing),
            ("profiles leftovers", &[], Nothing),
            ("self-update", &["--check"], Nothing),
            ("completions", &["bash"], Nothing),
            ("info", &[], Nothing),
        ],
    )
}

pk_med_records::command_tests!(commands());
