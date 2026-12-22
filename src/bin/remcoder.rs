use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::error::ErrorKind;
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};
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

fn examples() -> String {
    format!(
        "\
Examples:
  remcoder match.dem                         pack match.dem into match.dem.{EXTENSION}
  remcoder match.dem.{EXTENSION}                    restore match.dem from it
  remcoder replays                           pack each *.dem in replays that has no archive yet
  remcoder                                   find the game's replays folder, ask, then pack it
  remcoder pack match.dem                    write match.dem.{EXTENSION}, print the size breakdown
  remcoder pack match.dem --profile light    faster, a larger archive
  remcoder pack replays --out-dir archives   pack each *.dem in the folder replays
  remcoder pack --game-folder                pack the replays in the game's replays folder
  remcoder verify archives                   restore each archive in memory and check, write nothing
  remcoder unpack match.dem.{EXTENSION} -o a.dem    restore the replay to a.dem
  remcoder pack - -o - < a.dem > a.{EXTENSION}      pack from standard input to standard output
  remcoder info match.dem.{EXTENSION}               what the archive holds, without restoring it
  remcoder completions fish                  shell completions on standard output
  remcoder man                               the manual page on standard output

Files with no command:
  Each file is looked at. An archive is restored, any other file is packed
  with the balanced profile and checked. The output goes next to the input.
  A folder packs each *.{REPLAY_EXTENSION} in it that has no archive yet; nothing is restored.
  With no file at all, on a terminal, the Deadlock replays folder is found
  through Steam and, after asking, packed the same way.
  Nothing else can be set this way: use the commands for that.

The game's replays folder:
  --game-folder on pack, unpack, verify and info stands for the Deadlock
  replays folder. It is found through the Steam libraries listed in
  steamapps/libraryfolders.vdf, in the library that has Deadlock installed.

Several files and folders:
  pack, unpack, verify and info take one or more files or folders and work
  through them one after another. Every file is attempted, even after one
  fails. Each gets its own report; with more than one file a summary line ends
  the run.
  A folder stands for the files directly in it, sorted by name: *.{REPLAY_EXTENSION} for pack,
  *.{EXTENSION} for unpack, verify and info. Subfolders and other files, such as
  *.{REPLAY_EXTENSION}.partial, are left alone. A file from a folder whose output exists
  already is skipped, so a second run only does the new files. A file named
  on the command line whose output exists is refused with exit code 4.

Standard input and output:
  For pack and unpack, - as FILE reads standard input and -o - writes standard
  output; - without -o also writes standard output. verify and info read an
  archive from -. The input is read whole into memory, not streamed. When the
  data goes to standard output, the report goes to standard error.

Exit codes:
  0  done
  1  failed: a file could not be read, written or removed, or another error
  2  the command line was not understood
  3  the archive is damaged, is not an archive, or does not restore
  4  the output file exists; nothing is ever overwritten
  With several files, the code is the worst outcome: 3 before 1 before 4.

{EXPERIMENTAL}"
    )
}

fn pack_examples() -> String {
    format!(
        "\
Examples:
  remcoder pack match.dem                   write match.dem.{EXTENSION}
  remcoder pack match.dem --profile max     the smallest archive, the slowest
  remcoder pack *.dem --out-dir archives    write archives/<name>.dem.{EXTENSION} for each
  remcoder pack replays                     pack each *.dem in the folder replays
  remcoder pack match.dem --json --threads 2
  remcoder pack - -o - < match.dem > match.dem.{EXTENSION}
  remcoder pack replays --remove-original   keep only the archives, each proven first

{EXPERIMENTAL}
The original is only removed with --remove-original, once the archive on disk
is proven to restore it."
    )
}

fn unpack_examples() -> String {
    format!(
        "\
Examples:
  remcoder unpack match.dem.{EXTENSION} -o restored.dem
  remcoder unpack archives --out-dir restored
  remcoder unpack archives --remove-archive
  remcoder unpack match.dem.{EXTENSION} --json
  remcoder unpack - -o - < match.dem.{EXTENSION} > match.dem"
    )
}

fn verify_examples() -> String {
    format!(
        "\
Examples:
  remcoder verify match.dem.{EXTENSION}
  remcoder verify archives
  remcoder verify archives/*.{EXTENSION} --json"
    )
}

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = examples(),
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[arg(
        value_name = "FILE",
        help = "Files to restore if they are archives, or else to pack with the balanced profile \
                and check. Each output goes next to its file. A folder packs each *.dem in it \
                that has no archive yet. With no FILE, on a terminal: find the Deadlock replays \
                folder through Steam, ask, then pack it like a folder"
    )]
    files: Vec<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    #[command(
        about = "Pack files, restore each archive in memory and compare; write an archive only if \
                 it gives its input back. Prints the size breakdown",
        long_about = "Pack files, restore each archive in memory and compare; write an archive \
                      only if it gives its input back. Prints the size breakdown.\n\n\
                      Any file can be packed. What is not understood as a replay is stored as \
                      it is and the breakdown says how much that was. The input is only read \
                      and never changed; it is removed only with --remove-original, once the \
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
    },
    #[command(about = "Show what archives hold without restoring them")]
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
        help = "Do not restore and compare the archive before writing it. Faster, but nothing \
                has checked the archive: it is marked as not verified, and `remcoder verify` \
                should be run on it before it is trusted"
    )]
    no_verify: bool,
    #[arg(
        long,
        conflicts_with = "no_verify",
        help = "Remove each original once its archive is on disk under its final name, read \
                back and proven to restore it to the same size and SHA-256. A file that fails \
                or is skipped keeps its original. Not with --no-verify or -"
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
    text: String,
    json: Value,
    input_left: InputLeft,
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

#[derive(Default)]
struct Tally {
    done: u64,
    skipped: u64,
    failed: u64,
    read: u64,
    written: u64,
    removed: u64,
}

struct Batch {
    json: bool,
    report_to: Stream,
    removing: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse_from(wild::args_os());
    match run(cli) {
        Ok(outcome) => ExitCode::from(outcome.code()),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(Outcome::of(&error).code())
        }
    }
}

fn usage_error(message: &str) -> ! {
    Cli::command()
        .error(ErrorKind::ArgumentConflict, message)
        .exit()
}

fn set_threads(threads: Option<usize>) -> Result<()> {
    if let Some(threads) = threads {
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build_global()
            .context("setting the number of threads")?;
    }
    Ok(())
}

fn run(cli: Cli) -> Result<Outcome> {
    let Some(command) = cli.command else {
        let outcome = if cli.files.is_empty() {
            ask_then_pack_the_replays()
        } else {
            bare(cli.files)
        };
        wait_for_enter_if_the_console_window_is_our_own();
        return outcome;
    };
    match command {
        Command::Pack(arguments) => pack(arguments),
        Command::Unpack(arguments) => unpack(arguments),
        Command::Verify {
            archives,
            game_folder,
            json,
            threads,
        } => {
            refuse_standard_input_misused(&archives);
            set_threads(threads)?;
            let items = items(with_the_replays_folder(archives, game_folder)?, EXTENSION)?;
            Batch::to_standard_output(json).each(&items, |item| verify_one(&item.input))
        }
        Command::Info {
            archives,
            game_folder,
            json,
        } => {
            refuse_standard_input_misused(&archives);
            let items = items(with_the_replays_folder(archives, game_folder)?, EXTENSION)?;
            Batch::to_standard_output(json).each(&items, |item| info_one(&item.input))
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

fn pack(arguments: PackArgs) -> Result<Outcome> {
    let PackArgs {
        files,
        game_folder,
        profile,
        no_verify,
        remove_original,
        output,
        out_dir,
        level,
        json,
        threads,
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
    set_threads(threads)?;
    if remove_original {
        eprintln!(
            "warning: the archive format is experimental: archives are only promised to be \
             readable by remcoder {WRITTEN_BY}, the version that wrote them. Keep this version \
             of the tool."
        );
    }
    let options = PackOptions {
        level: level.into(),
        profile: profile.into(),
        verify: !no_verify,
        ..PackOptions::default()
    };
    let items = items(
        with_the_replays_folder(files, game_folder)?,
        REPLAY_EXTENSION,
    )?;
    let batch = Batch {
        json,
        report_to,
        removing: remove_original,
    };
    batch.each(&items, |item| {
        let target = target(item, output.as_deref(), out_dir.as_deref(), with_extension)?;
        pack_one(&item.input, &target, &options, remove_original)
    })
}

fn unpack(arguments: UnpackArgs) -> Result<Outcome> {
    let UnpackArgs {
        archives,
        game_folder,
        output,
        out_dir,
        remove_archive,
        json,
        threads,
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
    set_threads(threads)?;
    let items = items(with_the_replays_folder(archives, game_folder)?, EXTENSION)?;
    let batch = Batch {
        json,
        report_to,
        removing: remove_archive,
    };
    batch.each(&items, |item| {
        let target = target(
            item,
            output.as_deref(),
            out_dir.as_deref(),
            without_extension,
        )?;
        unpack_one(&item.input, &target, remove_archive)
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
        eprintln!("no *.{extension} in {}", folder.display());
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
    eprintln!("Deadlock replays: {}", folder.display());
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

fn ask_then_pack_the_replays() -> Result<Outcome> {
    if !io::stdin().is_terminal() {
        eprint!("{}", Cli::command().render_help());
        return Ok(Outcome::Usage);
    }
    let folder = with_the_replays_folder(Vec::new(), true)?;
    let items = items(folder, REPLAY_EXTENSION)?;
    let waiting = items.iter().filter(|item| has_no_archive_yet(item)).count();
    if waiting == 0 {
        eprintln!("Every replay there has an archive already.");
        return Ok(Outcome::Done);
    }
    eprint!(
        "{waiting} of {} replays have no archive yet. Pack them next to the originals? [y/N] ",
        items.len()
    );
    let mut answer = String::new();
    io::stdin()
        .read_line(&mut answer)
        .context("reading the answer")?;
    if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        eprintln!("Nothing was packed.");
        return Ok(Outcome::Done);
    }
    bare_items(&items)
}

fn has_no_archive_yet(item: &Item) -> bool {
    match &item.input {
        Input::File(file) => {
            beside_or_in(file, None, with_extension).is_ok_and(|archive| !archive.exists())
        }
        Input::StandardInput => false,
    }
}

fn bare(files: Vec<PathBuf>) -> Result<Outcome> {
    if files.iter().any(|file| is_standard_stream(file)) {
        usage_error(STANDARD_STREAMS_NEED_A_COMMAND);
    }
    bare_items(&items(files, REPLAY_EXTENSION)?)
}

fn bare_items(items: &[Item]) -> Result<Outcome> {
    let options = PackOptions::default();
    Batch::to_standard_output(false).each(items, |item| {
        let Input::File(file) = &item.input else {
            bail!(STANDARD_STREAMS_NEED_A_COMMAND);
        };
        if !item.in_folder && is_archive(file)? {
            let target = Target::File(beside_or_in(file, None, without_extension)?);
            unpack_one(&item.input, &target, false)
        } else {
            let target = Target::File(beside_or_in(file, None, with_extension)?);
            pack_one(&item.input, &target, &options, false)
        }
    })
}

fn is_archive(path: &Path) -> Result<bool> {
    let mut head = Vec::with_capacity(MAGIC.len());
    File::open(path)
        .and_then(|file| file.take(MAGIC.len() as u64).read_to_end(&mut head))
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(head == MAGIC)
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
    print_to(Stream::Out, bytes)
}

fn print_to(stream: Stream, bytes: &[u8]) -> Result<Printed> {
    let (written, name) = match stream {
        Stream::Out => (
            write_all_and_flush(io::stdout().lock(), bytes),
            "standard output",
        ),
        Stream::Err => (
            write_all_and_flush(io::stderr().lock(), bytes),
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

impl InputLeft {
    fn describe(&self, input: &str) -> String {
        match self {
            InputLeft::Untouched => format!("kept {input}\n"),
            InputLeft::Removed => format!("removed {input}\n"),
            InputLeft::RemovalFailed(reason) => format!("kept {input}: {reason}\n"),
        }
    }
}

impl Input {
    fn name(&self) -> String {
        match self {
            Input::File(path) => path.display().to_string(),
            Input::StandardInput => "standard input".to_owned(),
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

impl Batch {
    fn to_standard_output(json: bool) -> Batch {
        Batch {
            json,
            report_to: Stream::Out,
            removing: false,
        }
    }

    fn each(
        &self,
        items: &[Item],
        mut work_on_one_file_failing_alone: impl FnMut(&Item) -> Result<Done>,
    ) -> Result<Outcome> {
        let several_files = items.len() > 1;
        let mut tally = Tally::default();
        let mut worst = Outcome::Done;
        for item in items {
            let result = work_on_one_file_failing_alone(item);
            let (report, outcome) = self.report(item, result, several_files, &mut tally);
            worst = worst.max(outcome);
            if let Printed::ReaderGone = print_to(self.report_to, report.as_bytes())? {
                return Ok(worst);
            }
        }
        if several_files {
            self.summarize(&tally, items.len())?;
        }
        Ok(worst)
    }

    fn report(
        &self,
        item: &Item,
        result: Result<Done>,
        several_files: bool,
        tally: &mut Tally,
    ) -> (String, Outcome) {
        match result {
            Ok(done) => self.done(item, done, several_files, tally),
            Err(error) => match error.downcast_ref::<OutputExists>() {
                Some(OutputExists(output)) if item.in_folder => {
                    tally.skipped += 1;
                    (self.skipped(item, output), Outcome::Done)
                }
                _ => {
                    tally.failed += 1;
                    self.failed(item, &error)
                }
            },
        }
    }

    fn done(
        &self,
        item: &Item,
        mut done: Done,
        several_files: bool,
        tally: &mut Tally,
    ) -> (String, Outcome) {
        tally.done += 1;
        tally.read += done.read;
        tally.written += done.written;
        let input = item.input.name();
        let outcome = match &done.input_left {
            InputLeft::Removed => {
                tally.removed += 1;
                Outcome::Done
            }
            InputLeft::RemovalFailed(_) => Outcome::Failed,
            InputLeft::Untouched => Outcome::Done,
        };
        if self.removing {
            done.json["input_removed"] = (done.input_left == InputLeft::Removed).into();
            if let InputLeft::RemovalFailed(reason) = &done.input_left {
                done.json["removal_error"] = reason.as_str().into();
            }
            done.text.push_str(&done.input_left.describe(&input));
        }
        let report = if self.json {
            format!("{}\n", done.json)
        } else if several_files {
            format!("== {input}\n{}", done.text)
        } else {
            done.text
        };
        (report, outcome)
    }

    fn skipped(&self, item: &Item, output: &Path) -> String {
        if !self.json {
            return format!(
                "skipped {}: {} exists\n",
                item.input.name(),
                output.display()
            );
        }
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
    }

    fn failed(&self, item: &Item, error: &anyhow::Error) -> (String, Outcome) {
        let outcome = Outcome::of(error);
        eprintln!("error: {error:#}");
        if !self.json {
            return (String::new(), outcome);
        }
        let mut failure = json!({
            "input": item.input.json_name(),
            "ok": false,
            "error": format!("{error:#}"),
            "exit_code": outcome.code(),
        });
        if self.removing {
            failure["input_removed"] = false.into();
        }
        (format!("{failure}\n"), outcome)
    }

    fn summarize(&self, tally: &Tally, files: usize) -> Result<()> {
        let Tally {
            done,
            skipped,
            failed,
            read,
            written,
            removed,
        } = tally;
        let mut summary = format!(
            "{files} files: {done} done, {skipped} skipped, {failed} failed; read {read} bytes, \
             wrote {written} bytes"
        );
        if self.removing {
            let kept = files as u64 - removed;
            summary.push_str(&format!("; removed {removed}, kept {kept}"));
        }
        let json_lines_stay_alone_on_standard_output = self.json;
        let summary_to = if json_lines_stay_alone_on_standard_output {
            Stream::Err
        } else {
            self.report_to
        };
        print_to(summary_to, format!("{summary}\n").as_bytes())?;
        Ok(())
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
) -> Result<Done> {
    target.refuse_existing_before_the_work_starts()?;
    let bytes = input.read()?;
    let name = input.name();
    let Packed { archive, report } =
        with_spinner_on_terminal(format!("packing {name} ({} bytes)", bytes.len()), || {
            archive::pack(&bytes, options)
        })
        .with_context(|| format!("packing {name}"))?;
    target.write(&archive)?;
    warn_on_standard_error_of_levels_that_failed(&report);
    let input_left = if remove_original {
        let original = Fingerprint::of(&bytes);
        let restored_from_disk = |on_disk: Vec<u8>| Ok(archive::unpack(&on_disk)?);
        remove_input_once_proven(input, target, &original, &original, restored_from_disk)?
    } else {
        InputLeft::Untouched
    };
    Ok(Done {
        read: bytes.len() as u64,
        written: archive.len() as u64,
        text: format!("{report}\nwrote {}\n", target.name()),
        json: pack_json(input, target, &report),
        input_left,
    })
}

fn unpack_one(input: &Input, target: &Target, remove_archive: bool) -> Result<Done> {
    target.refuse_existing_before_the_work_starts()?;
    let (archive, file) = restore(input)?;
    target.write(&file)?;
    let input_left = if remove_archive {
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
        text: format!(
            "restored {} bytes  sha256 {sha}\nwrote {}\n",
            file.len(),
            target.name()
        ),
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

fn verify_one(input: &Input) -> Result<Done> {
    let (archive, file) = restore(input)?;
    let sha = hex(&Sha256::digest(&file));
    Ok(Done {
        read: archive.len() as u64,
        written: 0,
        text: format!("ok: restores to {} bytes  sha256 {sha}\n", file.len()),
        json: json!({
            "input": input.json_name(),
            "ok": true,
            "restored_bytes": file.len(),
            "sha256": sha,
        }),
        input_left: InputLeft::Untouched,
    })
}

fn info_one(input: &Input) -> Result<Done> {
    let bytes = input.read()?;
    let info = archive::inspect(&bytes).with_context(|| format!("reading {}", input.name()))?;
    Ok(Done {
        read: bytes.len() as u64,
        written: 0,
        text: info_text(&info),
        json: info_json(input, &info),
        input_left: InputLeft::Untouched,
    })
}

fn with_spinner_on_terminal<T>(message: String, work: impl FnOnce() -> T) -> T {
    let spinner = if io::stderr().is_terminal() {
        ProgressBar::new_spinner()
    } else {
        ProgressBar::hidden()
    };
    if let Ok(style) = ProgressStyle::with_template("{spinner} {msg} {elapsed}") {
        spinner.set_style(style);
    }
    spinner.set_message(message);
    spinner.enable_steady_tick(Duration::from_millis(120));
    let result = work();
    spinner.finish_and_clear();
    result
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).with_context(|| format!("reading {}", path.display()))
}

fn restore(input: &Input) -> Result<(Vec<u8>, Vec<u8>)> {
    let bytes = input.read()?;
    let name = input.name();
    let file = with_spinner_on_terminal(format!("restoring {name}"), || archive::unpack(&bytes))
        .with_context(|| format!("restoring {name}"))?;
    Ok((bytes, file))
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
        Err(error) => {
            let reason = format!("removing it failed: {error}");
            eprintln!("warning: {} was kept, {reason}", input.display());
            InputLeft::RemovalFailed(reason)
        }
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

fn warn_on_standard_error_of_levels_that_failed(report: &Report) {
    for step in &report.stepped_down {
        let missing_from_this_build = matches!(step.reason, LevelError::NoCodec);
        if !missing_from_this_build {
            eprintln!(
                "warning: level {} failed and was not used: {}",
                step.level.name(),
                step.reason
            );
        }
    }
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

fn codecs_text(codecs: &[KnownCodec]) -> String {
    codecs
        .iter()
        .map(|known| format!("codec     {}, {}\n", known.codec, known.name))
        .collect()
}

fn info_text(info: &Info) -> String {
    let verified = if info.verified {
        "yes, restored and compared by pack"
    } else {
        "NO: packed with --no-verify; run verify before trusting it"
    };
    let mut text = format!(
        "original  {:>12} bytes  sha256 {}\narchive   {:>12} bytes\nlevel     {}\nprofile   {}\nverified  {verified}\nformat    experimental, container version {}\nwritten   by version {}\n{}\n{:<26}{:>9}{:>13}{:>13}\n",
        info.original,
        hex(&info.sha256),
        info.archive,
        info.level.name(),
        info.profile.name(),
        info.container_version,
        info.written_by,
        codecs_text(&info.codecs),
        "column",
        "coding",
        "raw bytes",
        "coded bytes"
    );
    for column in &info.columns {
        text.push_str(&format!(
            "{:<26}{:>9}{:>13}{:>13}\n",
            column_name(column.key),
            column.coding.name(),
            column.raw,
            column.coded
        ));
    }
    if info.columns.iter().any(|c| c.key.layer == Layer::Entity) {
        text.push_str(
            "\nEntity columns are named by number here: their names come from walking\nthe replay, which `pack` does and `info` does not.\n",
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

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
