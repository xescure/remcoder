use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::error::ErrorKind;
use clap::{Args, ColorChoice, CommandFactory, Parser, Subcommand, ValueEnum};
use jobs::{Jobs, Work, peak_of, threads_of_each_file};
use look::{
    HEADING, LITERAL, QUIET, STRONG, Symbols, error_label, paint, symbols_for_this_terminal,
    warning_label,
};
use progress::{Board, InFlight, fitted_lines};
use remcoder::archive::{
    self, Info, LevelError, MAGIC, PackOptions, Packed, Profile, Report, UnpackError, WRITTEN_BY,
    column_name, hex,
};
use remcoder::backend::ColumnSize;
use remcoder::codec::Level;
use remcoder::columns::{ColumnKey, Layer};
use remcoder::format::{CONTAINER_VERSION, KnownCodec};
use remcoder::steam;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use text::{Finish, Look, Paths, Tally, Words, tip_line};

mod jobs;
mod look;
mod progress;
mod text;

const EXTENSION: &str = "remc";
const REPLAY_EXTENSION: &str = "dem";
const STANDARD_STREAM: &str = "-";
const GAME_FOLDER_HELP: &str =
    "Work on the Deadlock replays folder, found through Steam, instead of naming a folder";
const STANDARD_STREAMS_NEED_A_COMMAND: &str =
    "- stands for standard input only with pack, unpack, verify and info";

const EXPERIMENTAL: &str = "\
The archive format is experimental: an archive can only be read by the build
that wrote it. Keep the original until the format is declared stable.";

const STYLES: clap::builder::Styles = clap::builder::Styles::styled()
    .header(HEADING)
    .usage(HEADING)
    .literal(LITERAL)
    .placeholder(look::ACCENT)
    .error(look::BAD)
    .valid(look::GOOD)
    .invalid(look::WARN);

fn heading(name: &str) -> String {
    paint(HEADING, name)
}

fn example_lines(examples: &[(&str, &str)]) -> String {
    let width = examples
        .iter()
        .map(|(command, _)| command.chars().count())
        .max()
        .unwrap_or(0);
    examples
        .iter()
        .map(|(command, what)| {
            let command = paint(LITERAL, look::padded(command, width));
            if what.is_empty() {
                format!("  {command}\n")
            } else {
                format!("  {command}  {what}\n")
            }
        })
        .collect()
}

fn symbol_table(symbols: &Symbols) -> String {
    use look::{BAD, GOOD, REMOVED, WARN};
    let cell = |symbol: &str, style, what: &str| format!("{} {what}", paint(style, symbol));
    let first = |symbol: &str, style, what: &str| {
        format!("{} {}", paint(style, symbol), look::padded(what, 26))
    };
    format!(
        "  {}{}\n  {}{}\n  {}{}\n",
        first(symbols.done, GOOD, "done"),
        cell(symbols.skipped, QUIET, "already there, skipped"),
        first(symbols.failed, BAD, "failed"),
        cell(symbols.warning, WARN, "warning"),
        first(symbols.removed, REMOVED, "removed"),
        cell(symbols.working, look::ACCENT, "working"),
    )
}

fn examples() -> String {
    let symbols = symbols_for_this_terminal();
    let examples = example_lines(&[
        (
            "remcoder match.dem",
            &format!("pack match.dem into match.dem.{EXTENSION}"),
        ),
        (
            &format!("remcoder match.dem.{EXTENSION}"),
            "restore match.dem from it",
        ),
        ("remcoder replays", "pack the folder's new replays"),
        (
            "remcoder",
            "find the game's replays folder, ask, then pack it",
        ),
        (
            "remcoder pack match.dem --profile light",
            "faster, a larger archive",
        ),
        (
            "remcoder pack --game-folder",
            "pack the game's replays folder",
        ),
        (
            "remcoder verify archives",
            "restore each archive in memory and check it",
        ),
        (
            &format!("remcoder unpack match.dem.{EXTENSION} -o a.dem"),
            "restore the replay to a.dem",
        ),
        (
            &format!("remcoder pack - -o - < a.dem > a.{EXTENSION}"),
            "standard input to standard output",
        ),
        (
            &format!("remcoder info match.dem.{EXTENSION}"),
            "what an archive holds",
        ),
        ("remcoder completions fish", "shell completions"),
        ("remcoder man", "the manual page"),
    ]);
    format!(
        "\
{}
{examples}
{}
  An archive is restored and any other file packed with the balanced profile,
  next to the input. A folder packs each *.{REPLAY_EXTENSION} in it that has no
  archive yet. With nothing named, on a terminal, the Deadlock replays folder
  is found through Steam and packed after asking.

{}
  A folder stands for the files directly in it: *.{REPLAY_EXTENSION} for pack, *.{EXTENSION} for
  the others; subfolders and *.{REPLAY_EXTENSION}.partial are left alone. Every file is tried,
  even after one fails, and a summary ends the run. A file from a folder whose
  output exists is skipped, so a second run only does the new ones.

{}
  An output that exists is refused with exit code 4. An original goes only
  with --remove-original or --remove-archive, once its replacement is proven.

{}
  - as FILE reads standard input and -o - writes standard output; the report
  then goes to standard error. The input is read whole into memory.

{}
{}
{}
  0  done
  1  failed: a file could not be read, written or removed
  2  the command line was not understood
  3  the archive is damaged, is not an archive, or does not restore
  4  the output exists
  With several files, the worst: 3 before 1 before 4.

{EXPERIMENTAL}",
        heading("Examples:"),
        heading("Files with no command:"),
        heading("Folders and several files:"),
        heading("Nothing is overwritten:"),
        heading("Standard input and output:"),
        heading("Symbols:"),
        symbol_table(&symbols),
        heading("Exit codes:"),
    )
}

fn pack_examples() -> String {
    format!(
        "\
{}
{}
{EXPERIMENTAL}
The original is only removed with --remove-original, once the archive on disk
is proven to restore it.",
        heading("Examples:"),
        example_lines(&[
            ("remcoder pack match.dem", ""),
            ("remcoder pack match.dem --profile max", ""),
            ("remcoder pack *.dem --out-dir archives", ""),
            ("remcoder pack replays --details", ""),
            ("remcoder pack match.dem --verify", ""),
            ("remcoder pack match.dem --json --threads 2", ""),
            (
                &format!("remcoder pack - -o - < match.dem > match.dem.{EXTENSION}"),
                "",
            ),
            ("remcoder pack replays --remove-original", ""),
        ])
    )
}

fn unpack_examples() -> String {
    format!(
        "{}\n{}",
        heading("Examples:"),
        example_lines(&[
            (
                &format!("remcoder unpack match.dem.{EXTENSION} -o restored.dem"),
                ""
            ),
            ("remcoder unpack archives --out-dir restored", ""),
            ("remcoder unpack archives --remove-archive", ""),
            (&format!("remcoder unpack match.dem.{EXTENSION} --json"), ""),
            (
                &format!("remcoder unpack - -o - < match.dem.{EXTENSION} > match.dem"),
                "",
            ),
        ])
    )
}

fn verify_examples() -> String {
    format!(
        "{}\n{}",
        heading("Examples:"),
        example_lines(&[
            (&format!("remcoder verify match.dem.{EXTENSION}"), ""),
            ("remcoder verify archives --details", ""),
            (
                &format!("remcoder verify archives/*.{EXTENSION} --json"),
                ""
            ),
        ])
    )
}

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = examples(),
    args_conflicts_with_subcommands = true,
    styles = STYLES
)]
struct Cli {
    #[arg(
        value_name = "FILE",
        help = "Files to restore if they are archives, or else to pack with the balanced \
                profile. Each output goes next to its file. A folder packs each *.dem in it \
                that has no archive yet. With no FILE, on a terminal: find the Deadlock replays \
                folder through Steam, ask, then pack it like a folder"
    )]
    files: Vec<PathBuf>,
    #[arg(
        long,
        global = true,
        value_enum,
        value_name = "WHEN",
        default_value_t = ColorChoice::Auto,
        help = "Colour the text: auto (only on a terminal), always or never. NO_COLOR and \
                CLICOLOR_FORCE are honoured with auto"
    )]
    color: ColorChoice,
    #[arg(
        long,
        global = true,
        help = "Show everything: paths, SHA-256, the size of each part of the archive and the \
                codecs. Without it the text is one or two lines per file"
    )]
    details: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(
        about = "Pack files into archives; with --verify, write an archive only once it is \
                 restored in memory and gives its input back",
        long_about = "Pack files into archives; with --verify, write an archive only once it is \
                      restored in memory and gives its input back. Without it, run remcoder \
                      verify on the archives later.\n\n\
                      Any file can be packed. What is not understood as a replay is stored as \
                      it is, and --details says how much that was. The input is only read and \
                      never changed; it is removed only with --remove-original, once the \
                      archive on disk is proven to restore it. The archive format is \
                      experimental.",
        after_help = pack_examples()
    )]
    Pack(PackArgs),
    #[command(
        about = "Restore the original files and check their size and SHA-256",
        after_help = unpack_examples()
    )]
    Unpack(UnpackArgs),
    #[command(
        about = "Restore archives in memory and check size and SHA-256; write nothing",
        after_help = verify_examples()
    )]
    Verify {
        #[arg(
            required_unless_present = "game_folder",
            value_name = "ARCHIVE",
            help = format!(
                "Archives to check, or folders to check each *.{EXTENSION} in. - reads one \
                 from standard input"
            )
        )]
        archives: Vec<PathBuf>,
        #[arg(
            long,
            conflicts_with = "archives",
            help = GAME_FOLDER_HELP
        )]
        game_folder: bool,
        #[arg(
            long,
            help = "Print one JSON object per archive, one per line, instead of text"
        )]
        json: bool,
        #[arg(
            long,
            value_name = "N",
            help = "Worker threads for restoring [default: one per CPU]"
        )]
        threads: Option<usize>,
        #[arg(
            long,
            value_name = "N",
            help = "Archives to check at once, never more than worker threads [default: one per \
                    worker thread, as long as the memory each archive is expected to need fits \
                    in 80% of the memory available at the start]"
        )]
        jobs: Option<NonZeroUsize>,
    },
    #[command(
        about = "Show what archives hold without restoring them; --details adds every column"
    )]
    Info {
        #[arg(
            required_unless_present = "game_folder",
            value_name = "ARCHIVE",
            help = format!(
                "Archives to describe, or folders to describe each *.{EXTENSION} in. - reads \
                 one from standard input"
            )
        )]
        archives: Vec<PathBuf>,
        #[arg(
            long,
            conflicts_with = "archives",
            help = GAME_FOLDER_HELP
        )]
        game_folder: bool,
        #[arg(
            long,
            help = "Print one JSON object per archive, one per line, instead of text"
        )]
        json: bool,
    },
    #[command(about = "Print shell completions on standard output")]
    Completions {
        #[arg(help = "The shell to write completions for")]
        shell: clap_complete::Shell,
    },
    #[command(
        about = "Print the manual page on standard output, or write one page per command into a \
                 directory"
    )]
    Man {
        #[arg(help = "Directory to write remcoder.1 and a page per command into")]
        dir: Option<PathBuf>,
    },
}

#[derive(Args)]
struct PackArgs {
    #[arg(
        required_unless_present = "game_folder",
        value_name = "FILE",
        help = "Files to pack, or folders to pack each *.dem in. - is standard input, read \
                whole into memory, not streamed"
    )]
    files: Vec<PathBuf>,
    #[arg(
        long,
        conflicts_with = "files",
        help = GAME_FOLDER_HELP
    )]
    game_folder: bool,
    #[arg(
        long,
        value_enum,
        default_value_t = ProfileArg::Balanced,
        help = "How hard to compress. Each profile restores to the same file"
    )]
    profile: ProfileArg,
    #[arg(
        long,
        help = "Restore the archive in memory and compare it with the input before finishing"
    )]
    verify: bool,
    #[arg(
        long,
        help = "Verify each archive first, as --verify does, whatever else is given; then remove \
                its original once the archive is on disk under its final name, read back and \
                proven to restore it to the same size and SHA-256. A file that fails or is \
                skipped keeps its original. Not with -"
    )]
    remove_original: bool,
    #[arg(
        short,
        long,
        conflicts_with = "out_dir",
        help = format!(
            "Archive to write [default: <FILE>.{EXTENSION}, or standard output for -]; - writes \
             standard output. Only with a single FILE, not a folder. Never overwritten"
        )
    )]
    output: Option<PathBuf>,
    #[arg(
        long,
        value_name = "DIR",
        help = format!(
            "Directory to write the archives into, as <name of FILE>.{EXTENSION}. \
             Created if missing"
        )
    )]
    out_dir: Option<PathBuf>,
    #[arg(
        long,
        value_enum,
        default_value_t = LevelArg::Entities,
        hide = true,
        help = "How much of the replay's structure to use. If an archive at this level does \
                not restore exactly, the next lower level is used and the breakdown says so. \
                A knob for debugging, left out of the help"
    )]
    level: LevelArg,
    #[arg(
        long,
        help = "Print one JSON object per file, one per line, instead of text"
    )]
    json: bool,
    #[arg(
        long,
        value_name = "N",
        help = "Worker threads [default: one per CPU]. The archive is the same at any number. \
                Packing a large replay with profile max takes up to 0.7 GB of memory per \
                thread that is compressing"
    )]
    threads: Option<usize>,
    #[arg(
        long,
        value_name = "N",
        help = "Files to pack at once [default: one per worker thread, as long as the memory each \
                file is expected to need fits in 80% of the memory available at the start]"
    )]
    jobs: Option<NonZeroUsize>,
}

#[derive(Args)]
struct UnpackArgs {
    #[arg(
        required_unless_present = "game_folder",
        value_name = "ARCHIVE",
        help = format!(
            "Archives to restore, or folders to restore each *.{EXTENSION} in. - is standard \
             input, read whole into memory, not streamed"
        )
    )]
    archives: Vec<PathBuf>,
    #[arg(
        long,
        conflicts_with = "archives",
        help = GAME_FOLDER_HELP
    )]
    game_folder: bool,
    #[arg(
        short,
        long,
        conflicts_with = "out_dir",
        help = format!(
            "File to write [default: <ARCHIVE> without \".{EXTENSION}\", or standard output \
             for -]; - writes standard output. Only with a single ARCHIVE, not a folder. Never \
             overwritten"
        )
    )]
    output: Option<PathBuf>,
    #[arg(
        long,
        value_name = "DIR",
        help = format!(
            "Directory to write the restored files into, under the archive's name \
             without \".{EXTENSION}\". Created if missing"
        )
    )]
    out_dir: Option<PathBuf>,
    #[arg(
        long,
        help = "Remove each archive once the restored file is on disk under its final name, \
                read back and proven to match the size and SHA-256 the archive records. A file \
                that fails or is skipped keeps its archive. Not with -"
    )]
    remove_archive: bool,
    #[arg(
        long,
        help = "Print one JSON object per archive, one per line, instead of text"
    )]
    json: bool,
    #[arg(
        long,
        value_name = "N",
        help = "Worker threads for restoring [default: one per CPU]. The restored file is the \
                same at any number"
    )]
    threads: Option<usize>,
    #[arg(
        long,
        value_name = "N",
        help = "Archives to restore at once, never more than worker threads [default: one per \
                worker thread, as long as the memory each archive is expected to need fits in \
                80% of the memory available at the start]"
    )]
    jobs: Option<NonZeroUsize>,
}

#[derive(Clone, Copy, ValueEnum)]
enum ProfileArg {
    #[value(help = "Fastest: about 0.3 s per MB, about 4.5 times smaller than Valve's .dem.bz2")]
    Light,
    #[value(help = "About 0.65 s per MB, about 5.1 times smaller than Valve's .dem.bz2")]
    Balanced,
    #[value(help = "Slowest: about 1.1 s per MB, about 5.2 times smaller than Valve's .dem.bz2")]
    Max,
}

impl From<ProfileArg> for Profile {
    fn from(profile: ProfileArg) -> Profile {
        match profile {
            ProfileArg::Light => Profile::Light,
            ProfileArg::Balanced => Profile::Balanced,
            ProfileArg::Max => Profile::Max,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum LevelArg {
    #[value(help = "Frame bodies as they are")]
    Raw,
    #[value(help = "Messages split into fields")]
    Messages,
    #[value(help = "Entity updates split per class and field")]
    Entities,
}

impl From<LevelArg> for Level {
    fn from(level: LevelArg) -> Level {
        match level {
            LevelArg::Raw => Level::Raw,
            LevelArg::Messages => Level::Messages,
            LevelArg::Entities => Level::Entities,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{} exists; refusing to overwrite it", .0.display())]
struct OutputExists(PathBuf);

#[derive(Debug, thiserror::Error)]
#[error("{} as read back from disk does not give the input back; the input is kept", .0.display())]
struct NotProven(PathBuf);

#[derive(Debug, thiserror::Error)]
#[error("{} changed after it was read; it is kept", .0.display())]
struct InputChanged(PathBuf);

#[derive(Debug, PartialEq, Eq)]
struct Fingerprint {
    bytes: u64,
    sha256: [u8; 32],
}

impl Fingerprint {
    fn of(data: &[u8]) -> Fingerprint {
        Fingerprint {
            bytes: data.len() as u64,
            sha256: Sha256::digest(data).into(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum InputLeft {
    Untouched,
    Removed,
    RemovalFailed(String),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Done,
    Exists,
    Failed,
    Damaged,
    Usage,
}

impl Outcome {
    fn of(error: &anyhow::Error) -> Outcome {
        if error.downcast_ref::<UnpackError>().is_some() {
            Outcome::Damaged
        } else if error.downcast_ref::<OutputExists>().is_some() {
            Outcome::Exists
        } else {
            Outcome::Failed
        }
    }

    fn code(self) -> u8 {
        match self {
            Outcome::Done => 0,
            Outcome::Failed => 1,
            Outcome::Damaged => 3,
            Outcome::Exists => 4,
            Outcome::Usage => 2,
        }
    }
}

struct Done {
    read: u64,
    written: u64,
    shown: Shown,
    json: Value,
    input_left: InputLeft,
}

enum Shown {
    Packed {
        report: Box<Report>,
        output: String,
    },
    Restored {
        archive: u64,
        file: u64,
        sha256: String,
        took: Duration,
        output: String,
    },
    Verified {
        file: u64,
        sha256: String,
        took: Duration,
    },
    Described(Box<Info>),
}

enum Input {
    File(PathBuf),
    StandardInput,
}

enum Target {
    File(PathBuf),
    StandardOutput,
}

struct Item {
    input: Input,
    in_folder: bool,
}

#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

#[derive(Clone, Copy)]
struct Output {
    symbols: Symbols,
    details: bool,
}

struct Batch {
    output: Output,
    words: Words,
    json: bool,
    report_to: Stream,
    removing: bool,
    threads: Option<usize>,
    threads_go_to: ThreadsGoTo,
    jobs: Jobs,
}

#[derive(Clone, Copy)]
enum ThreadsGoTo {
    AnyFile,
    TheirOwnFile,
}

struct SoFar {
    tally: Tally,
    worst: Outcome,
    reported: usize,
    reader_gone: bool,
}

struct Reported {
    to_report: String,
    to_standard_error: String,
    outcome: Outcome,
}

const PACKING: Words = Words {
    one: "replay",
    noun: "replays",
    done: "packed",
    skipped: "already packed",
    finish: Finish::Packed,
};
const RESTORING: Words = Words {
    one: "archive",
    noun: "archives",
    done: "restored",
    skipped: "already restored",
    finish: Finish::Restored,
};
const VERIFYING: Words = Words {
    one: "archive",
    noun: "archives",
    done: "restore exactly",
    skipped: "skipped",
    finish: Finish::Checked,
};
const DESCRIBING: Words = Words {
    one: "archive",
    noun: "archives",
    done: "read",
    skipped: "skipped",
    finish: Finish::Read,
};
const BARE_FILES: Words = Words {
    one: "file",
    noun: "files",
    done: "done",
    skipped: "already packed",
    finish: Finish::Packed,
};

fn main() -> ExitCode {
    let arguments: Vec<OsString> = wild::args_os().collect();
    use_colour(colour_asked_for(&arguments));
    let cli = Cli::parse_from(arguments);
    use_colour(cli.color);
    match run(cli) {
        Ok(outcome) => ExitCode::from(outcome.code()),
        Err(error) => {
            anstream::eprint!("{}", error_text(&error));
            ExitCode::from(Outcome::of(&error).code())
        }
    }
}

fn error_text(error: &anyhow::Error) -> String {
    let mut text = format!("{} {}\n", error_label(), causes(error));
    if let Some(tip) = tip_for(error) {
        text.push_str(&tip_line(tip));
    }
    text
}

fn causes(error: &anyhow::Error) -> String {
    let mut kept: Vec<String> = Vec::new();
    for cause in error.chain().map(|cause| cause.to_string()) {
        let said_already = kept
            .last()
            .is_some_and(|last| last.ends_with(&format!(": {cause}")));
        if !said_already {
            kept.push(cause);
        }
    }
    kept.join(": ")
}

fn in_short(error: &anyhow::Error) -> Option<String> {
    let unpack = error.downcast_ref::<UnpackError>()?;
    Some(match unpack {
        UnpackError::NotAnArchive
        | UnpackError::Unknown(_)
        | UnpackError::Newer { .. }
        | UnpackError::NoCodec(_)
        | UnpackError::OutOfMemory(_) => unpack.to_string(),
        UnpackError::CutOff => String::from("the archive is cut off and cannot be restored"),
        _ => String::from("the archive is damaged and cannot be restored"),
    })
}

fn tip_for(error: &anyhow::Error) -> Option<&'static str> {
    if error.downcast_ref::<OutputExists>().is_some() {
        return Some(
            "nothing is ever overwritten: move it away, or write elsewhere with -o or --out-dir",
        );
    }
    match error.downcast_ref::<UnpackError>()? {
        UnpackError::NotAnArchive => Some("to make an archive of a replay, use remcoder pack"),
        UnpackError::Newer { .. } | UnpackError::NoCodec(_) | UnpackError::OutOfMemory(_) => None,
        _ => Some("keep the original replay: this archive cannot give it back"),
    }
}

fn use_colour(choice: ColorChoice) {
    let choice = match choice {
        ColorChoice::Auto => anstream::ColorChoice::Auto,
        ColorChoice::Always => anstream::ColorChoice::Always,
        ColorChoice::Never => anstream::ColorChoice::Never,
    };
    choice.write_global();
}

fn colour_asked_for(arguments: &[OsString]) -> ColorChoice {
    let mut asked = ColorChoice::Auto;
    let mut words = arguments
        .iter()
        .skip(1)
        .map(|word| word.to_str().unwrap_or_default());
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        let value = match word.strip_prefix("--color") {
            Some("") => words.next(),
            Some(rest) => rest.strip_prefix('='),
            None => None,
        };
        if let Some(choice) = value.and_then(|value| ValueEnum::from_str(value, false).ok()) {
            asked = choice;
        }
    }
    asked
}

fn usage_error(message: &str) -> ! {
    Cli::command()
        .error(ErrorKind::ArgumentConflict, message)
        .exit()
}

fn thread_pool(threads: Option<usize>) -> Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.unwrap_or(0))
        .build()
        .context("setting the number of threads")
}

fn run(cli: Cli) -> Result<Outcome> {
    let output = Output {
        symbols: symbols_for_this_terminal(),
        details: cli.details,
    };
    let Some(command) = cli.command else {
        let outcome = if cli.files.is_empty() {
            ask_then_pack_the_replays(output)
        } else {
            bare(cli.files, output)
        };
        let outcome = outcome.or_else(|error| {
            anstream::eprint!("{}", error_text(&error));
            Ok(Outcome::of(&error))
        });
        wait_for_enter_if_the_console_window_is_our_own();
        return outcome;
    };
    match command {
        Command::Pack(arguments) => pack(arguments, output),
        Command::Unpack(arguments) => unpack(arguments, output),
        Command::Verify {
            archives,
            game_folder,
            json,
            threads,
            jobs,
        } => {
            refuse_standard_input_misused(&archives);
            let items = items(with_the_replays_folder(archives, game_folder)?, EXTENSION)?;
            let batch = Batch {
                threads_go_to: ThreadsGoTo::TheirOwnFile,
                jobs: jobs.map_or(Jobs::Automatic, Jobs::AtMost),
                ..Batch::to_standard_output(output, VERIFYING, json, threads)
            };
            batch.each(
                &items,
                |_| None,
                |item| peak_of(Work::Verify, item.input.size_once_restored()),
                |item, flight| verify_one(&item.input, flight),
            )
        }
        Command::Info {
            archives,
            game_folder,
            json,
        } => {
            refuse_standard_input_misused(&archives);
            let items = items(with_the_replays_folder(archives, game_folder)?, EXTENSION)?;
            Batch::to_standard_output(output, DESCRIBING, json, None).each(
                &items,
                |_| None,
                |_| 0,
                |item, flight| info_one(&item.input, flight),
            )
        }
        Command::Completions { shell } => {
            let mut completions = Vec::new();
            clap_complete::generate(
                shell,
                &mut with_hidden_arguments_removed(Cli::command()),
                "remcoder",
                &mut completions,
            );
            print(&completions)?;
            Ok(Outcome::Done)
        }
        Command::Man { dir: None } => {
            let mut page = Vec::new();
            clap_mangen::Man::new(Cli::command())
                .render(&mut page)
                .context("writing the manual page")?;
            print(&page)?;
            Ok(Outcome::Done)
        }
        Command::Man { dir: Some(dir) } => {
            fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            clap_mangen::generate_to(Cli::command(), &dir)
                .with_context(|| format!("writing manual pages to {}", dir.display()))?;
            Ok(Outcome::Done)
        }
    }
}

fn pack(arguments: PackArgs, output_look: Output) -> Result<Outcome> {
    let PackArgs {
        files,
        game_folder,
        profile,
        verify,
        remove_original,
        output,
        out_dir,
        level,
        json,
        threads,
        jobs,
    } = arguments;
    refuse_output_with_several_files_or_a_folder(&files, game_folder, output.as_deref(), "archive");
    let reads_standard_input = refuse_standard_input_misused(&files);
    let report_to = refuse_standard_output_misused(
        reads_standard_input,
        output.as_deref(),
        out_dir.as_deref(),
        json,
        "an archive",
    );
    refuse_removal_with_standard_streams(
        remove_original,
        "--remove-original",
        reads_standard_input,
        output.as_deref(),
    );
    if remove_original {
        anstream::eprintln!(
            "{} the archive format is experimental: archives are only promised to be \
             readable by remcoder {WRITTEN_BY}, the version that wrote them. Keep this version \
             of the tool.",
            warning_label()
        );
    }
    let options = PackOptions {
        level: level.into(),
        profile: profile.into(),
        verify: verify || remove_original,
        ..PackOptions::default()
    };
    let items = items(
        with_the_replays_folder(files, game_folder)?,
        REPLAY_EXTENSION,
    )?;
    let batch = Batch {
        output: output_look,
        words: PACKING,
        json,
        report_to,
        removing: remove_original,
        threads,
        threads_go_to: ThreadsGoTo::AnyFile,
        jobs: jobs.map_or(Jobs::Automatic, Jobs::AtMost),
    };
    let target_of =
        |item: &Item| target(item, output.as_deref(), out_dir.as_deref(), with_extension);
    let file_of = |item: &Item| file_in(target_of(item));
    let peak = |item: &Item| peak_of(Work::Pack(options.profile), item.input.size());
    batch.each(&items, file_of, peak, |item, flight| {
        let target = target_of(item)?;
        pack_one(&item.input, &target, &options, remove_original, flight)
    })
}

fn unpack(arguments: UnpackArgs, output_look: Output) -> Result<Outcome> {
    let UnpackArgs {
        archives,
        game_folder,
        output,
        out_dir,
        remove_archive,
        json,
        threads,
        jobs,
    } = arguments;
    refuse_output_with_several_files_or_a_folder(&archives, game_folder, output.as_deref(), "file");
    let reads_standard_input = refuse_standard_input_misused(&archives);
    let report_to = refuse_standard_output_misused(
        reads_standard_input,
        output.as_deref(),
        out_dir.as_deref(),
        json,
        "a replay",
    );
    refuse_removal_with_standard_streams(
        remove_archive,
        "--remove-archive",
        reads_standard_input,
        output.as_deref(),
    );
    let items = items(with_the_replays_folder(archives, game_folder)?, EXTENSION)?;
    let batch = Batch {
        output: output_look,
        words: RESTORING,
        json,
        report_to,
        removing: remove_archive,
        threads,
        threads_go_to: ThreadsGoTo::TheirOwnFile,
        jobs: jobs.map_or(Jobs::Automatic, Jobs::AtMost),
    };
    let target_of = |item: &Item| {
        target(
            item,
            output.as_deref(),
            out_dir.as_deref(),
            without_extension,
        )
    };
    let file_of = |item: &Item| file_in(target_of(item));
    let peak = |item: &Item| peak_of(Work::Unpack, item.input.size_once_restored());
    batch.each(&items, file_of, peak, |item, flight| {
        let target = target_of(item)?;
        unpack_one(&item.input, &target, remove_archive, flight)
    })
}

fn target(
    item: &Item,
    output: Option<&Path>,
    out_dir: Option<&Path>,
    rename: impl FnOnce(&std::ffi::OsStr) -> Result<OsString>,
) -> Result<Target> {
    Ok(match (output, &item.input) {
        (Some(output), _) if is_standard_stream(output) => Target::StandardOutput,
        (Some(output), _) => Target::File(output.to_path_buf()),
        (None, Input::StandardInput) => Target::StandardOutput,
        (None, Input::File(file)) => Target::File(beside_or_in(file, out_dir, rename)?),
    })
}

fn is_standard_stream(path: &Path) -> bool {
    path == Path::new(STANDARD_STREAM)
}

fn refuse_standard_input_misused(inputs: &[PathBuf]) -> bool {
    let dashes = inputs
        .iter()
        .filter(|input| is_standard_stream(input))
        .count();
    if dashes == 0 {
        return false;
    }
    if dashes > 1 {
        usage_error("- stands for standard input and can be given only once");
    }
    if inputs.iter().any(|input| input.is_dir()) {
        usage_error("- cannot be given together with a folder");
    }
    if io::stdin().is_terminal() {
        usage_error("- reads standard input, which is a terminal; redirect a file into it");
    }
    true
}

fn refuse_standard_output_misused(
    reads_standard_input: bool,
    output: Option<&Path>,
    out_dir: Option<&Path>,
    json: bool,
    data: &str,
) -> Stream {
    if reads_standard_input && out_dir.is_some() {
        usage_error("standard input has no name to write it under in --out-dir; use -o");
    }
    let writes_standard_output = output.map_or(reads_standard_input, is_standard_stream);
    if !writes_standard_output {
        return Stream::Out;
    }
    if json {
        usage_error(&format!(
            "--json cannot share standard output with {data}; write it to a file with -o"
        ));
    }
    if io::stdout().is_terminal() {
        usage_error(&format!(
            "refusing to write {data} to a terminal; redirect standard output or use -o"
        ));
    }
    Stream::Err
}

fn refuse_removal_with_standard_streams(
    removes: bool,
    flag: &str,
    reads_standard_input: bool,
    output: Option<&Path>,
) {
    if removes && (reads_standard_input || output.is_some_and(is_standard_stream)) {
        usage_error(&format!(
            "{flag} removes files, so it cannot be used with -"
        ));
    }
}

fn with_hidden_arguments_removed(cli: clap::Command) -> clap::Command {
    let names: Vec<String> = cli
        .get_subcommands()
        .map(|command| command.get_name().to_owned())
        .collect();
    names.iter().fold(cli, |cli, name| {
        cli.mut_subcommand(name, |command| {
            clap::Command::new(command.get_name().to_owned())
                .about(command.get_about().cloned().unwrap_or_default())
                .args(
                    command
                        .get_arguments()
                        .filter(|arg| !arg.is_hide_set())
                        .cloned(),
                )
        })
    })
}

fn refuse_output_with_several_files_or_a_folder(
    inputs: &[PathBuf],
    game_folder: bool,
    output: Option<&Path>,
    what: &str,
) {
    if output.is_none() {
        return;
    }
    if inputs.len() > 1 {
        usage_error(&format!(
            "--output names one {what}; use --out-dir with several files"
        ));
    }
    if game_folder || inputs.iter().any(|input| input.is_dir()) {
        usage_error(&format!(
            "--output names one {what}; use --out-dir with a folder"
        ));
    }
}

fn items(arguments: Vec<PathBuf>, extension: &str) -> Result<Vec<Item>> {
    let lists = arguments
        .into_iter()
        .map(|argument| {
            if argument.is_dir() {
                files_in_folder(&argument, extension)
            } else if is_standard_stream(&argument) {
                Ok(vec![Item {
                    input: Input::StandardInput,
                    in_folder: false,
                }])
            } else {
                Ok(vec![Item {
                    input: Input::File(argument),
                    in_folder: false,
                }])
            }
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(lists.into_iter().flatten().collect())
}

fn files_in_folder(folder: &Path, extension: &str) -> Result<Vec<Item>> {
    let listing = || format!("listing {}", folder.display());
    let mut paths = fs::read_dir(folder)
        .with_context(listing)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()
        .with_context(listing)?;
    paths.retain(|path| path.extension().is_some_and(|e| e == extension) && path.is_file());
    paths.sort();
    if paths.is_empty() {
        anstream::eprintln!(
            "{} no *.{extension} in {}",
            paint(QUIET, symbols_for_this_terminal().skipped),
            folder.display()
        );
    }
    Ok(paths
        .into_iter()
        .map(|path| Item {
            input: Input::File(path),
            in_folder: true,
        })
        .collect())
}

fn with_the_replays_folder(files: Vec<PathBuf>, game_folder: bool) -> Result<Vec<PathBuf>> {
    if !game_folder {
        return Ok(files);
    }
    let folder = steam::deadlock_replays(&this_environment(), &steam::OnDisk)?;
    anstream::eprintln!(
        "{} {}",
        paint(QUIET, "Deadlock replays:"),
        paint(STRONG, folder.display())
    );
    Ok(vec![folder])
}

#[cfg(not(windows))]
fn this_environment() -> steam::Environment {
    steam::Environment::Unix {
        home: std::env::home_dir(),
    }
}

#[cfg(windows)]
fn this_environment() -> steam::Environment {
    steam::Environment::Windows {
        steam_path_in_registry: steam_path_in_registry(),
    }
}

#[cfg(windows)]
fn steam_path_in_registry() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, value) = (wide(r"Software\Valve\Steam"), wide("SteamPath"));
    let mut path = [0u16; 1024];
    let mut bytes = std::mem::size_of_val(&path) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            path.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    let length = path.iter().position(|&unit| unit == 0)?;
    (status == ERROR_SUCCESS && length > 0)
        .then(|| PathBuf::from(OsString::from_wide(&path[..length])))
}

fn ask_then_pack_the_replays(output: Output) -> Result<Outcome> {
    if !io::stdin().is_terminal() {
        anstream::eprint!("{}", Cli::command().render_help().ansi());
        return Ok(Outcome::Usage);
    }
    let folder = with_the_replays_folder(Vec::new(), true)?;
    let items = items(folder, REPLAY_EXTENSION)?;
    if items.is_empty() {
        return Ok(Outcome::Done);
    }
    let waiting = items.iter().filter(|item| has_no_archive_yet(item)).count();
    if waiting == 0 {
        anstream::eprintln!(
            "{} {} {}",
            paint(QUIET, output.symbols.skipped),
            paint(
                STRONG,
                format!("All {} replays are packed already.", items.len())
            ),
            paint(look::ACCENT, "Rem goes back to sleep.")
        );
        return Ok(Outcome::Done);
    }
    anstream::eprint!(
        "{} of {} replays are not packed yet. Pack them next to the originals? {} ",
        paint(STRONG, waiting),
        items.len(),
        paint(QUIET, "[y/N]")
    );
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("reading the answer")?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        anstream::eprintln!("Nothing was packed.");
        return Ok(Outcome::Done);
    }
    bare_items(&items, output)
}

fn has_no_archive_yet(item: &Item) -> bool {
    match &item.input {
        Input::File(file) => {
            beside_or_in(file, None, with_extension).is_ok_and(|archive| !archive.exists())
        }
        Input::StandardInput => false,
    }
}

fn bare(files: Vec<PathBuf>, output: Output) -> Result<Outcome> {
    if files.iter().any(|file| is_standard_stream(file)) {
        usage_error(STANDARD_STREAMS_NEED_A_COMMAND);
    }
    refuse_a_command_read_as_a_file(&files);
    bare_items(&items(files, REPLAY_EXTENSION)?, output)
}

fn refuse_a_command_read_as_a_file(files: &[PathBuf]) {
    let Some(first) = files.first() else {
        return;
    };
    let command = first.to_string_lossy();
    if !first.exists() && Cli::command().find_subcommand(command.as_ref()).is_some() {
        usage_error(&format!(
            "{command} reads as a file name because an option came before it; put options \
             after the command, as in remcoder {command} FILE --details"
        ));
    }
}

fn bare_items(items: &[Item], output: Output) -> Result<Outcome> {
    let options = PackOptions::default();
    let batch = Batch {
        jobs: Jobs::Automatic,
        ..Batch::to_standard_output(output, BARE_FILES, false, None)
    };
    let restores =
        |item: &Item, file: &Path| -> Result<bool> { Ok(!item.in_folder && is_archive(file)?) };
    let file_of = |item: &Item| {
        let Input::File(file) = &item.input else {
            return None;
        };
        let restores = restores(item, file).ok()?;
        let rename = if restores {
            without_extension
        } else {
            with_extension
        };
        beside_or_in(file, None, rename).ok()
    };
    let peak = |item: &Item| match &item.input {
        Input::File(file) if restores(item, file).unwrap_or(false) => {
            peak_of(Work::Unpack, item.input.size_once_restored())
        }
        _ => peak_of(Work::Pack(options.profile), item.input.size()),
    };
    batch.each(items, file_of, peak, |item, flight| {
        let Input::File(file) = &item.input else {
            bail!(STANDARD_STREAMS_NEED_A_COMMAND);
        };
        if restores(item, file)? {
            let target = Target::File(beside_or_in(file, None, without_extension)?);
            unpack_one(&item.input, &target, false, flight)
        } else {
            let target = Target::File(beside_or_in(file, None, with_extension)?);
            pack_one(&item.input, &target, &options, false, flight)
        }
    })
}

fn file_in(target: Result<Target>) -> Option<PathBuf> {
    match target {
        Ok(Target::File(path)) => Some(path),
        Ok(Target::StandardOutput) | Err(_) => None,
    }
}

fn settled_without_work(item: &Item, output: Option<PathBuf>) -> Option<anyhow::Error> {
    if let Some(output) = output
        && output.try_exists().unwrap_or(false)
    {
        return Some(OutputExists(output).into());
    }
    let Input::File(input) = &item.input else {
        return None;
    };
    let missing = fs::metadata(input).err()?;
    Some(anyhow::Error::new(missing).context(format!("reading {}", input.display())))
}

fn is_archive(path: &Path) -> Result<bool> {
    Ok(start_of(path, MAGIC.len())? == MAGIC)
}

fn start_of(path: &Path, bytes: usize) -> Result<Vec<u8>> {
    let mut start = Vec::with_capacity(bytes);
    File::open(path)
        .and_then(|file| file.take(bytes as u64).read_to_end(&mut start))
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(start)
}

#[cfg(windows)]
fn wait_for_enter_if_the_console_window_is_our_own() {
    let mut processes = [0u32; 2];
    let processes_sharing_the_console = unsafe {
        windows_sys::Win32::System::Console::GetConsoleProcessList(processes.as_mut_ptr(), 2)
    };
    if processes_sharing_the_console == 1 {
        eprint!("Press Enter to close this window.");
        let _closing_either_way = io::stdin().read_line(&mut String::new());
    }
}

#[cfg(not(windows))]
fn wait_for_enter_if_the_console_window_is_our_own() {}

enum Printed {
    Yes,
    ReaderGone,
}

fn print(bytes: &[u8]) -> Result<Printed> {
    print_to(Stream::Out, bytes, Styled::No)
}

#[derive(Clone, Copy)]
enum Styled {
    Yes,
    No,
}

fn print_to(stream: Stream, bytes: &[u8], styled: Styled) -> Result<Printed> {
    if bytes.is_empty() {
        return Ok(Printed::Yes);
    }
    let (written, name) = match (stream, styled) {
        (Stream::Out, Styled::No) => (
            write_all_and_flush(io::stdout().lock(), bytes),
            "standard output",
        ),
        (Stream::Out, Styled::Yes) => (
            write_all_and_flush(anstream::stdout().lock(), bytes),
            "standard output",
        ),
        (Stream::Err, Styled::No) => (
            write_all_and_flush(io::stderr().lock(), bytes),
            "standard error",
        ),
        (Stream::Err, Styled::Yes) => (
            write_all_and_flush(anstream::stderr().lock(), bytes),
            "standard error",
        ),
    };
    match written {
        Ok(()) => Ok(Printed::Yes),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(Printed::ReaderGone),
        Err(error) => Err(error).with_context(|| format!("writing to {name}")),
    }
}

fn write_all_and_flush(mut sink: impl Write, bytes: &[u8]) -> io::Result<()> {
    sink.write_all(bytes).and_then(|()| sink.flush())
}

impl Input {
    fn name(&self) -> String {
        match self {
            Input::File(path) => path.display().to_string(),
            Input::StandardInput => "standard input".to_owned(),
        }
    }

    fn short_name(&self) -> String {
        match self {
            Input::File(path) => path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            ),
            Input::StandardInput => "standard input".to_owned(),
        }
    }

    fn size(&self) -> u64 {
        match self {
            Input::File(path) => fs::metadata(path).map_or(0, |metadata| metadata.len()),
            Input::StandardInput => 0,
        }
    }

    fn size_once_restored(&self) -> u64 {
        match self {
            Input::File(path) => start_of(path, archive::ORIGINAL_SIZE_IS_WITHIN)
                .ok()
                .and_then(|start| archive::original_size(&start))
                .unwrap_or_else(|| self.size()),
            Input::StandardInput => 0,
        }
    }

    fn json_name(&self) -> String {
        match self {
            Input::File(path) => path.display().to_string(),
            Input::StandardInput => STANDARD_STREAM.to_owned(),
        }
    }

    fn read(&self) -> Result<Vec<u8>> {
        match self {
            Input::File(path) => read(path),
            Input::StandardInput => {
                let mut bytes = Vec::new();
                io::stdin()
                    .lock()
                    .read_to_end(&mut bytes)
                    .context("reading standard input")?;
                Ok(bytes)
            }
        }
    }
}

impl Target {
    fn name(&self) -> String {
        match self {
            Target::File(path) => path.display().to_string(),
            Target::StandardOutput => "standard output".to_owned(),
        }
    }

    fn json_name(&self) -> String {
        match self {
            Target::File(path) => path.display().to_string(),
            Target::StandardOutput => STANDARD_STREAM.to_owned(),
        }
    }

    fn refuse_existing_before_the_work_starts(&self) -> Result<()> {
        match self {
            Target::File(path) => refuse_existing_before_the_work_starts(path),
            Target::StandardOutput => Ok(()),
        }
    }

    fn write(&self, data: &[u8]) -> Result<()> {
        match self {
            Target::File(path) => write_new(path, data),
            Target::StandardOutput => {
                write_all_and_flush(io::stdout().lock(), data).context("writing to standard output")
            }
        }
    }
}

fn terminal_columns(stream: Stream) -> Option<usize> {
    let (terminal, on_a_terminal) = match stream {
        Stream::Out => (console::Term::stdout(), io::stdout().is_terminal()),
        Stream::Err => (console::Term::stderr(), io::stderr().is_terminal()),
    };
    on_a_terminal
        .then(|| terminal.size_checked())
        .flatten()
        .map(|(_, columns)| usize::from(columns))
}

fn columns_of(stream: Stream) -> Option<usize> {
    terminal_columns(stream).map(|columns| columns.saturating_sub(1))
}

fn progress_is_drawn() -> bool {
    io::stderr().is_terminal() && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

fn standard_error_is_coloured() -> bool {
    anstream::AutoStream::choice(&io::stderr()) != anstream::ColorChoice::Never
}

impl Batch {
    fn to_standard_output(
        output: Output,
        words: Words,
        json: bool,
        threads: Option<usize>,
    ) -> Batch {
        Batch {
            output,
            words,
            json,
            report_to: Stream::Out,
            removing: false,
            threads,
            threads_go_to: ThreadsGoTo::AnyFile,
            jobs: Jobs::AtMost(NonZeroUsize::MIN),
        }
    }

    fn pools(&self, files: usize) -> Result<Vec<rayon::ThreadPool>> {
        let shared = thread_pool(self.threads)?;
        let threads = shared.current_num_threads();
        let files_at_once = self.jobs.at_once(threads).get().min(files);
        match self.threads_go_to {
            ThreadsGoTo::AnyFile => Ok(vec![shared]),
            ThreadsGoTo::TheirOwnFile => threads_of_each_file(threads, files_at_once)
                .into_iter()
                .map(|threads| thread_pool(Some(threads)))
                .collect(),
        }
    }

    fn each(
        &self,
        items: &[Item],
        output_of: impl Fn(&Item) -> Option<PathBuf>,
        peak_memory_of: impl Fn(&Item) -> u64 + Sync,
        work_on_one_file_failing_alone: impl Fn(&Item, &InFlight) -> Result<Done> + Sync,
    ) -> Result<Outcome> {
        let started = Instant::now();
        let longest_name = items
            .iter()
            .map(|item| item.input.short_name().chars().count())
            .max()
            .unwrap_or(0);
        let look_now = || {
            Look::new(
                self.output.symbols,
                self.output.details,
                longest_name,
                columns_of(self.report_to),
            )
        };
        let look = look_now();
        let drawn = progress_is_drawn();
        let board = Board::new(
            drawn,
            items.len(),
            items.iter().map(|item| item.input.size()).sum(),
            self.words.noun,
            self.output.symbols,
            standard_error_is_coloured(),
        );
        let several_files = items.len() > 1;
        let so_far = Mutex::new(SoFar {
            tally: Tally::default(),
            worst: Outcome::Done,
            reported: 0,
            reader_gone: false,
        });
        let lock = || so_far.lock().unwrap_or_else(PoisonError::into_inner);
        let report = |item: &Item, result: Result<Done>| -> Result<()> {
            let mut so_far = lock();
            let skipped_before = so_far.tally.skipped;
            let mut reported = self.report(&look_now(), item, result, &mut so_far.tally);
            board.finished(item.input.size(), so_far.tally.skipped == skipped_before);
            if several_files
                && so_far.reported > 0
                && !self.json
                && matches!(self.words.finish, Finish::Read)
            {
                reported.to_report.insert(0, '\n');
            }
            so_far.reported += 1;
            so_far.worst = so_far.worst.max(reported.outcome);
            let printed = board.above(|| {
                if let Some(columns) = terminal_columns(self.report_to).filter(|_| drawn) {
                    reported.to_report = fitted_lines(&reported.to_report, columns);
                }
                self.print(&reported)
            });
            if let Printed::ReaderGone = printed? {
                so_far.reader_gone = true;
            }
            Ok(())
        };
        let mut to_work_on = Vec::with_capacity(items.len());
        for item in items {
            if lock().reader_gone {
                break;
            }
            match settled_without_work(item, output_of(item)) {
                Some(error) => report(item, Err(error))?,
                None => to_work_on.push(item),
            }
        }
        let pools = self.pools(to_work_on.len())?;
        let threads = pools
            .iter()
            .map(rayon::ThreadPool::current_num_threads)
            .sum();
        let at_once = match self.threads_go_to {
            ThreadsGoTo::AnyFile => self.jobs.at_once(threads),
            ThreadsGoTo::TheirOwnFile => {
                NonZeroUsize::new(pools.len()).unwrap_or(NonZeroUsize::MIN)
            }
        };
        let admission = self.jobs.admission(threads);
        let printed = archive::several_at_once(
            &to_work_on,
            at_once,
            &pools,
            |at, item| admission.admit(at, peak_memory_of(item)),
            |item| {
                if lock().reader_gone {
                    return Ok(());
                }
                let name = look.name(&item.input.short_name());
                let flight = board.start(&format!("{name:<0$}", look.name_width));
                let result = work_on_one_file_failing_alone(item, &flight);
                drop(flight);
                report(item, result)
            },
        );
        board.clear();
        printed.into_iter().collect::<Result<()>>()?;
        let SoFar {
            tally,
            worst,
            reader_gone,
            ..
        } = so_far.into_inner().unwrap_or_else(PoisonError::into_inner);
        if reader_gone {
            return Ok(worst);
        }
        if several_files || items.iter().any(|item| item.in_folder) {
            self.summarize(&look_now(), &tally, items.len(), started.elapsed())?;
        }
        Ok(worst)
    }

    fn print(&self, reported: &Reported) -> Result<Printed> {
        print_to(
            Stream::Err,
            reported.to_standard_error.as_bytes(),
            Styled::Yes,
        )?;
        let styled = if self.json { Styled::No } else { Styled::Yes };
        print_to(self.report_to, reported.to_report.as_bytes(), styled)
    }

    fn report(
        &self,
        look: &Look,
        item: &Item,
        result: Result<Done>,
        tally: &mut Tally,
    ) -> Reported {
        match result {
            Ok(done) => self.done(look, item, done, tally),
            Err(error) => match error.downcast_ref::<OutputExists>() {
                Some(OutputExists(output)) if item.in_folder => {
                    tally.skipped += 1;
                    self.skipped(look, item, output)
                }
                _ => {
                    tally.failed += 1;
                    self.failed(look, item, &error)
                }
            },
        }
    }

    fn done(&self, look: &Look, item: &Item, mut done: Done, tally: &mut Tally) -> Reported {
        tally.done += 1;
        tally.read += done.read;
        tally.written += done.written;
        let input = item.input.name();
        let mut to_standard_error = String::new();
        let outcome = match &done.input_left {
            InputLeft::Removed => {
                tally.removed += 1;
                Outcome::Done
            }
            InputLeft::RemovalFailed(reason) => {
                to_standard_error
                    .push_str(&format!("{} {input} was kept, {reason}\n", warning_label()));
                Outcome::Failed
            }
            InputLeft::Untouched => Outcome::Done,
        };
        match &done.shown {
            Shown::Packed { report, .. } => {
                to_standard_error.insert_str(0, &levels_that_failed(report));
            }
            Shown::Restored { .. } => tally.restored += 1,
            Shown::Verified { .. } | Shown::Described(_) => {}
        }
        if self.removing {
            done.json["input_removed"] = (done.input_left == InputLeft::Removed).into();
            if let InputLeft::RemovalFailed(reason) = &done.input_left {
                done.json["removal_error"] = reason.as_str().into();
            }
        }
        let to_report = if self.json {
            format!("{}\n", done.json)
        } else {
            let mut text = shown_text(look, item, &done.shown);
            if done.input_left == InputLeft::Removed {
                text.push_str(&look.removed(&input));
            }
            text
        };
        Reported {
            to_report,
            to_standard_error,
            outcome,
        }
    }

    fn skipped(&self, look: &Look, item: &Item, output: &Path) -> Reported {
        let to_report = if self.json {
            let mut skipped = json!({
                "input": item.input.json_name(),
                "ok": true,
                "skipped": true,
                "output": output.display().to_string(),
            });
            if self.removing {
                skipped["input_removed"] = false.into();
            }
            format!("{skipped}\n")
        } else if look.details {
            look.skipped(
                &item.input.short_name(),
                self.words.skipped,
                &output.display().to_string(),
            )
        } else {
            String::new()
        };
        Reported {
            to_report,
            to_standard_error: String::new(),
            outcome: Outcome::Done,
        }
    }

    fn failed(&self, look: &Look, item: &Item, error: &anyhow::Error) -> Reported {
        let outcome = Outcome::of(error);
        let all_of_it = causes(error);
        let short = in_short(error);
        let to_standard_error = look.failed(
            &item.input.short_name(),
            short.as_deref().unwrap_or(&all_of_it),
            short.as_ref().map(|_| all_of_it.as_str()),
            tip_for(error),
        );
        let to_report = if self.json {
            let mut failure = json!({
                "input": item.input.json_name(),
                "ok": false,
                "error": format!("{error:#}"),
                "exit_code": outcome.code(),
            });
            if self.removing {
                failure["input_removed"] = false.into();
            }
            format!("{failure}\n")
        } else {
            String::new()
        };
        Reported {
            to_report,
            to_standard_error,
            outcome,
        }
    }

    fn summarize(&self, look: &Look, tally: &Tally, files: usize, took: Duration) -> Result<()> {
        let summary = look.summary(tally, files, &self.words, took);
        let json_lines_stay_alone_on_standard_output = self.json;
        let summary_to = if json_lines_stay_alone_on_standard_output {
            Stream::Err
        } else {
            self.report_to
        };
        print_to(summary_to, summary.as_bytes(), Styled::Yes)?;
        Ok(())
    }
}

fn shown_text(look: &Look, item: &Item, shown: &Shown) -> String {
    let name = item.input.short_name();
    let paths = |output: &str| Paths {
        input: item.input.name(),
        output: output.to_owned(),
    };
    match shown {
        Shown::Packed { report, output } => look.packed(&name, report, &paths(output)),
        Shown::Restored {
            archive,
            file,
            sha256,
            took,
            output,
        } => look.restored(&name, *archive, *file, sha256, *took, &paths(output)),
        Shown::Verified { file, sha256, took } => look.verified(&name, *file, sha256, *took),
        Shown::Described(info) => look.described(&name, info),
    }
}

fn beside_or_in(
    input: &Path,
    dir: Option<&Path>,
    rename: impl FnOnce(&std::ffi::OsStr) -> Result<OsString>,
) -> Result<PathBuf> {
    let name = input
        .file_name()
        .with_context(|| format!("{} does not name a file", input.display()))?;
    let name = rename(name)?;
    Ok(match dir {
        Some(dir) => {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            dir.join(name)
        }
        None => input.with_file_name(name),
    })
}

fn with_extension(name: &std::ffi::OsStr) -> Result<OsString> {
    let mut name = name.to_os_string();
    name.push(".");
    name.push(EXTENSION);
    Ok(name)
}

fn without_extension(name: &std::ffi::OsStr) -> Result<OsString> {
    let path = Path::new(name);
    match (path.extension(), path.file_stem()) {
        (Some(ext), Some(stem)) if ext == EXTENSION => Ok(stem.to_os_string()),
        _ => bail!(
            "{} does not end in .{EXTENSION}; restore it with: remcoder unpack -o <FILE>",
            path.display()
        ),
    }
}

fn pack_one(
    input: &Input,
    target: &Target,
    options: &PackOptions<'_>,
    remove_original: bool,
    flight: &InFlight,
) -> Result<Done> {
    target.refuse_existing_before_the_work_starts()?;
    flight.doing("reading");
    let bytes = input.read()?;
    let name = input.name();
    let packing = if options.verify {
        "packing and checking"
    } else {
        "packing"
    };
    flight.doing(&format!("{packing} {}", look::bytes(bytes.len() as u64)));
    let Packed { archive, report } =
        archive::pack(&bytes, options).with_context(|| format!("packing {name}"))?;
    flight.doing("writing");
    target.write(&archive)?;
    let input_left = if remove_original {
        flight.doing("proving the archive on disk before removing the original");
        let original = Fingerprint::of(&bytes);
        let restored_from_disk = |on_disk: Vec<u8>| Ok(archive::unpack(&on_disk)?);
        remove_input_once_proven(input, target, &original, &original, restored_from_disk)?
    } else {
        InputLeft::Untouched
    };
    Ok(Done {
        read: bytes.len() as u64,
        written: archive.len() as u64,
        json: pack_json(input, target, &report),
        shown: Shown::Packed {
            report: Box::new(report),
            output: target.name(),
        },
        input_left,
    })
}

fn unpack_one(
    input: &Input,
    target: &Target,
    remove_archive: bool,
    flight: &InFlight,
) -> Result<Done> {
    target.refuse_existing_before_the_work_starts()?;
    let (archive, file, took) = restore(input, flight)?;
    flight.doing("writing");
    target.write(&file)?;
    let input_left = if remove_archive {
        flight.doing("proving the replay on disk before removing the archive");
        let info = archive::inspect(&archive)?;
        let recorded = Fingerprint {
            bytes: info.original,
            sha256: info.sha256,
        };
        let as_read = Fingerprint::of(&archive);
        remove_input_once_proven(input, target, &as_read, &recorded, Ok)?
    } else {
        InputLeft::Untouched
    };
    let sha = hex(&Sha256::digest(&file));
    Ok(Done {
        read: archive.len() as u64,
        written: file.len() as u64,
        shown: Shown::Restored {
            archive: archive.len() as u64,
            file: file.len() as u64,
            sha256: sha.clone(),
            took,
            output: target.name(),
        },
        json: json!({
            "input": input.json_name(),
            "ok": true,
            "output": target.json_name(),
            "restored_bytes": file.len(),
            "sha256": sha,
        }),
        input_left,
    })
}

fn verify_one(input: &Input, flight: &InFlight) -> Result<Done> {
    flight.doing("reading");
    let archive = input.read()?;
    flight.doing(&format!("restoring {}", look::bytes(archive.len() as u64)));
    let started = Instant::now();
    let (file, sha256) =
        archive::verify(&archive).with_context(|| format!("restoring {}", input.name()))?;
    let took = started.elapsed();
    let sha = hex(&sha256);
    Ok(Done {
        read: archive.len() as u64,
        written: 0,
        shown: Shown::Verified {
            file,
            sha256: sha.clone(),
            took,
        },
        json: json!({
            "input": input.json_name(),
            "ok": true,
            "restored_bytes": file,
            "sha256": sha,
        }),
        input_left: InputLeft::Untouched,
    })
}

fn info_one(input: &Input, flight: &InFlight) -> Result<Done> {
    flight.doing("reading");
    let bytes = input.read()?;
    let info = archive::inspect(&bytes).with_context(|| format!("reading {}", input.name()))?;
    Ok(Done {
        read: bytes.len() as u64,
        written: 0,
        json: info_json(input, &info),
        shown: Shown::Described(Box::new(info)),
        input_left: InputLeft::Untouched,
    })
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).with_context(|| format!("reading {}", path.display()))
}

fn restore(input: &Input, flight: &InFlight) -> Result<(Vec<u8>, Vec<u8>, Duration)> {
    flight.doing("reading");
    let bytes = input.read()?;
    let name = input.name();
    flight.doing(&format!("restoring {}", look::bytes(bytes.len() as u64)));
    let started = Instant::now();
    let file = archive::unpack(&bytes).with_context(|| format!("restoring {name}"))?;
    Ok((bytes, file, started.elapsed()))
}

fn remove_input_once_proven(
    input: &Input,
    target: &Target,
    input_as_read: &Fingerprint,
    output_restores_to: &Fingerprint,
    restored_from: impl FnOnce(Vec<u8>) -> Result<Vec<u8>>,
) -> Result<InputLeft> {
    let (Input::File(input), Target::File(output)) = (input, target) else {
        bail!("only a file is removed, never a standard stream");
    };
    remove_once_proven(
        input,
        input_as_read,
        || prove_on_disk(output, output_restores_to, restored_from),
        |input| fs::remove_file(input),
    )
}

fn remove_once_proven(
    input: &Path,
    as_read: &Fingerprint,
    prove_output: impl FnOnce() -> Result<()>,
    remove: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<InputLeft> {
    prove_output()?;
    if Fingerprint::of(&read(input)?) != *as_read {
        bail!(InputChanged(input.to_path_buf()));
    }
    Ok(match remove(input) {
        Ok(()) => InputLeft::Removed,
        Err(error) => InputLeft::RemovalFailed(format!("removing it failed: {error}")),
    })
}

fn prove_on_disk(
    output: &Path,
    restores_to: &Fingerprint,
    restored_from: impl FnOnce(Vec<u8>) -> Result<Vec<u8>>,
) -> Result<()> {
    sync_folder_of(output)?;
    let restored = restored_from(read(output)?)
        .with_context(|| format!("checking {} as read back from disk", output.display()))?;
    if Fingerprint::of(&restored) != *restores_to {
        bail!(NotProven(output.to_path_buf()));
    }
    Ok(())
}

#[cfg(unix)]
fn sync_folder_of(path: &Path) -> Result<()> {
    let folder = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(folder)
        .and_then(|folder| folder.sync_all())
        .with_context(|| format!("flushing {} to disk", folder.display()))
}

#[cfg(not(unix))]
fn sync_folder_of(_names_reach_the_disk_with_the_file_on_windows: &Path) -> Result<()> {
    Ok(())
}

fn refuse_existing_before_the_work_starts(path: &Path) -> Result<()> {
    if path
        .try_exists()
        .with_context(|| format!("checking {}", path.display()))?
    {
        bail!(OutputExists(path.to_path_buf()));
    }
    Ok(())
}

fn write_new(path: &Path, data: &[u8]) -> Result<()> {
    write_new_with(path, |file| file.write_all(data))
}

fn write_new_with(path: &Path, fill: impl FnOnce(&mut File) -> io::Result<()>) -> Result<()> {
    let temporary = temporary_name(path)?;
    let mut file = File::create_new(&temporary)
        .with_context(|| format!("creating {}", temporary.display()))?;
    let written = fill(&mut file)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("writing {}", temporary.display()));
    drop(file);
    let placed = written.and_then(|()| link_without_overwriting(&temporary, path));
    let _final_name_keeps_the_data_if_placed = fs::remove_file(&temporary);
    placed
}

fn link_without_overwriting(temporary: &Path, path: &Path) -> Result<()> {
    match fs::hard_link(temporary, path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            bail!(OutputExists(path.to_path_buf()))
        }
        Err(_file_system_without_hard_links) => copy_new(temporary, path),
    }
}

fn copy_new(from: &Path, to: &Path) -> Result<()> {
    let mut target = match File::create_new(to) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            bail!(OutputExists(to.to_path_buf()))
        }
        Err(error) => return Err(error).with_context(|| format!("creating {}", to.display())),
    };
    let copied = File::open(from)
        .and_then(|mut source| io::copy(&mut source, &mut target))
        .and_then(|_| target.sync_all())
        .with_context(|| format!("writing {}", to.display()));
    drop(target);
    if copied.is_err() {
        let _created_by_this_call = fs::remove_file(to);
    }
    copied
}

fn temporary_name(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .with_context(|| format!("{} does not name a file", path.display()))?;
    let mut hidden = OsString::from(".");
    hidden.push(name);
    hidden.push(format!(".partial-{}", std::process::id()));
    Ok(path.with_file_name(hidden))
}

fn levels_that_failed(report: &Report) -> String {
    report
        .stepped_down
        .iter()
        .filter(|step| !matches!(step.reason, LevelError::NoCodec))
        .map(|step| {
            format!(
                "{} level {} failed and was not used: {}\n",
                warning_label(),
                step.level.name(),
                step.reason
            )
        })
        .collect()
}

fn columns_json(columns: &[ColumnSize], name: impl Fn(ColumnKey) -> String) -> Value {
    columns
        .iter()
        .map(|column| {
            json!({
                "layer": column.key.layer.name(),
                "id": column.key.id,
                "name": name(column.key),
                "coding": column.coding.name(),
                "items": column.items,
                "raw_bytes": column.raw,
                "coded_bytes": column.coded,
            })
        })
        .collect()
}

fn layers_json(columns: &[ColumnSize]) -> Value {
    Layer::ALL
        .into_iter()
        .map(|layer| {
            let of_layer = || columns.iter().filter(move |c| c.key.layer == layer);
            json!({
                "layer": layer.name(),
                "columns": of_layer().count(),
                "raw_bytes": of_layer().map(|c| c.raw).sum::<u64>(),
                "coded_bytes": of_layer().map(|c| c.coded).sum::<u64>(),
            })
        })
        .collect()
}

fn codecs_json(codecs: &[KnownCodec]) -> Value {
    codecs
        .iter()
        .map(|known| {
            json!({
                "stage": known.codec.stage.name(),
                "id": known.codec.id,
                "name": known.name,
                "version": known.codec.version,
            })
        })
        .collect()
}

fn pack_json(input: &Input, output: &Target, report: &Report) -> Value {
    let counts = &report.counts;
    let (side_raw, side_coded) = report.snappy_side();
    json!({
        "input": input.json_name(),
        "ok": true,
        "output": output.json_name(),
        "format": "experimental",
        "container_version": CONTAINER_VERSION,
        "codecs": codecs_json(&report.codecs),
        "original_bytes": report.original,
        "archive_bytes": report.archive,
        "sha256": hex(&report.sha256),
        "written_by": archive::WRITTEN_BY,
        "profile": report.profile.name(),
        "verified": report.verified,
        "requested_level": report.requested.name(),
        "level": report.level.name(),
        "stepped_down": report.stepped_down.iter().map(|step| json!({
            "level": step.level.name(),
            "reason": step.reason.to_string(),
        })).collect::<Value>(),
        "frames": {
            "total": counts.frames,
            "snappy": counts.snappy_frames,
            "snappy_recompressed": counts.snappy_recompressed,
            "snappy_side_info": counts.snappy_side_info,
            "snappy_kept_raw": counts.snappy_kept_raw,
            "codec_fallbacks": counts.codec_fallbacks,
            "first_codec_fallback": counts.first_fallback,
        },
        "not_understood": {
            "tail_bytes": report.tail(),
            "snappy_kept_raw_bytes": report.column(remcoder::snappy::column::KEPT_RAW).0,
            "codec_fallback_frames": counts.codec_fallbacks,
        },
        "snappy_side_info": { "raw_bytes": side_raw, "coded_bytes": side_coded },
        "header_bytes": report.overhead(),
        "layers": layers_json(&report.columns),
        "columns": columns_json(&report.columns, |key| report.column_name(key)),
        "seconds": {
            "pack": report.pack_time.as_secs_f64(),
            "verify": report.verify_time.as_secs_f64(),
        },
    })
}

fn info_json(archive: &Input, info: &Info) -> Value {
    json!({
        "input": archive.json_name(),
        "ok": true,
        "archive": archive.json_name(),
        "format": "experimental",
        "container_version": info.container_version,
        "codecs": codecs_json(&info.codecs),
        "archive_bytes": info.archive,
        "original_bytes": info.original,
        "sha256": hex(&info.sha256),
        "level": info.level.name(),
        "written_by": info.written_by,
        "profile": info.profile.name(),
        "verified": info.verified,
        "layers": layers_json(&info.columns),
        "columns": columns_json(&info.columns, column_name),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use remcoder::backend::BackendError;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("remcoder-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).ok();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let dir = scratch("failed-write");
        let target = dir.join("out.remc");
        let result = write_new_with(&target, |file| {
            file.write_all(b"half of it")?;
            Err(io::Error::other("disk full"))
        });
        assert!(result.is_err());
        assert_eq!(names(&dir), Vec::<String>::new());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_complete_write_appears_under_its_name_only() {
        let dir = scratch("complete-write");
        let target = dir.join("out.remc");
        assert!(write_new(&target, b"all of it").is_ok());
        assert_eq!(names(&dir), vec!["out.remc".to_string()]);
        assert_eq!(fs::read(&target).ok().as_deref(), Some(&b"all of it"[..]));
        let again = write_new(&target, b"other");
        assert!(again.is_err_and(|e| e.downcast_ref::<OutputExists>().is_some()));
        assert_eq!(names(&dir), vec!["out.remc".to_string()]);
        assert_eq!(fs::read(&target).ok().as_deref(), Some(&b"all of it"[..]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_copy_for_file_systems_without_links_never_overwrites() {
        let dir = scratch("copy-new");
        let (from, to) = (dir.join("from"), dir.join("to"));
        assert!(fs::write(&from, b"the data").is_ok());
        assert!(copy_new(&from, &to).is_ok());
        assert_eq!(fs::read(&to).ok().as_deref(), Some(&b"the data"[..]));
        assert!(fs::write(&from, b"other data").is_ok());
        let again = copy_new(&from, &to);
        assert!(again.is_err_and(|e| e.downcast_ref::<OutputExists>().is_some()));
        assert_eq!(fs::read(&to).ok().as_deref(), Some(&b"the data"[..]));
        assert!(copy_new(&dir.join("missing"), &dir.join("none")).is_err());
        assert_eq!(names(&dir), ["from", "to"]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn failing_step() -> Result<()> {
        bail!("injected failure")
    }

    fn remove(input: &Path) -> io::Result<()> {
        fs::remove_file(input)
    }

    #[test]
    fn an_output_not_proven_keeps_the_input() {
        let dir = scratch("not-proven");
        let input = dir.join("match.dem");
        assert!(fs::write(&input, b"the replay").is_ok());
        let as_read = Fingerprint::of(b"the replay");
        let kept = remove_once_proven(&input, &as_read, failing_step, remove);
        assert!(kept.is_err_and(|e| e.to_string() == "injected failure"));
        assert_eq!(fs::read(&input).ok().as_deref(), Some(&b"the replay"[..]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_input_changed_since_it_was_read_is_kept() {
        let dir = scratch("changed");
        let input = dir.join("match.dem");
        assert!(fs::write(&input, b"the replay, grown since").is_ok());
        let as_read = Fingerprint::of(b"the replay");
        let kept = remove_once_proven(&input, &as_read, || Ok(()), remove);
        assert!(kept.is_err_and(|e| e.downcast_ref::<InputChanged>().is_some()));
        assert!(input.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_removal_that_fails_is_reported_and_keeps_the_input() {
        let dir = scratch("removal-fails");
        let input = dir.join("match.dem");
        assert!(fs::write(&input, b"the replay").is_ok());
        let as_read = Fingerprint::of(b"the replay");
        let denied = |_: &Path| Err(io::Error::new(io::ErrorKind::PermissionDenied, "no access"));
        let left = remove_once_proven(&input, &as_read, || Ok(()), denied);
        assert!(
            matches!(left, Ok(InputLeft::RemovalFailed(reason)) if reason.contains("no access"))
        );
        assert!(input.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_proven_output_removes_exactly_its_input() {
        let dir = scratch("removed");
        for name in ["match.dem", "match.dem.remc", "other.dem"] {
            assert!(fs::write(dir.join(name), name).is_ok());
        }
        let input = dir.join("match.dem");
        let as_read = Fingerprint::of(b"match.dem");
        let left = remove_once_proven(&input, &as_read, || Ok(()), remove);
        assert_eq!(left.ok(), Some(InputLeft::Removed));
        assert_eq!(names(&dir), ["match.dem.remc", "other.dem"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_output_is_proven_only_by_what_is_on_disk() {
        let dir = scratch("proof");
        let output = dir.join("restored.dem");
        assert!(fs::write(&output, b"the replay").is_ok());
        let as_packed = Fingerprint::of(b"the replay");
        assert!(prove_on_disk(&output, &as_packed, Ok).is_ok());
        assert!(fs::write(&output, b"the replaY").is_ok());
        let differs = prove_on_disk(&output, &as_packed, Ok);
        assert!(differs.is_err_and(|e| e.downcast_ref::<NotProven>().is_some()));
        let restoring_fails = |_| failing_step().map(|()| Vec::new());
        assert!(prove_on_disk(&output, &as_packed, restoring_fails).is_err());
        assert!(prove_on_disk(&dir.join("missing"), &as_packed, Ok).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_column_is_named_in_words_and_said_once() {
        let damaged = UnpackError::Columns(BackendError::Column {
            key: ColumnKey::new(Layer::Entity, 7),
            problem: "its compressed data is damaged",
        });
        let error = anyhow::Error::new(damaged).context("restoring a.dem.remc");
        assert_eq!(
            causes(&error),
            "restoring a.dem.remc: the archive is damaged: entity column 7 is damaged: its \
             compressed data is damaged"
        );
        assert_eq!(
            in_short(&error).as_deref(),
            Some("the archive is damaged and cannot be restored")
        );
        assert_eq!(Outcome::of(&error).code(), 3);
        let not_ours = anyhow::Error::new(UnpackError::NotAnArchive).context("restoring a.dem");
        assert_eq!(
            in_short(&not_ours).as_deref(),
            Some("not a remcoder archive")
        );
    }

    #[test]
    fn archives_are_named_by_appending_and_stripping_the_extension() {
        let os = |s: &str| OsString::from(s);
        assert_eq!(
            with_extension(&os("match.dem")).ok(),
            Some(os("match.dem.remc"))
        );
        assert_eq!(
            without_extension(&os("match.dem.remc")).ok(),
            Some(os("match.dem"))
        );
        assert!(without_extension(&os("match.dem.arc")).is_err());
        assert!(without_extension(&os(".remc")).is_err());
    }
}
