use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};
use remcoder::archive::{
    self, Info, LevelError, MAGIC, PackOptions, Packed, Profile, Report, UnpackError, column_name,
    hex,
};
use remcoder::backend::ColumnSize;
use remcoder::codec::Level;
use remcoder::columns::{ColumnKey, Layer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const EXTENSION: &str = "remc";

const EXPERIMENTAL: &str = "\
The archive format is experimental: an archive can only be read by the build
that wrote it. Keep the original until the format is declared stable.";

fn examples() -> String {
    format!(
        "\
Examples:
  remcoder match.dem                         pack match.dem into match.dem.{EXTENSION}
  remcoder match.dem.{EXTENSION}                    restore match.dem from it
  remcoder pack match.dem                    write match.dem.{EXTENSION}, print the size breakdown
  remcoder pack match.dem --profile light    faster, a larger archive
  remcoder pack *.dem --out-dir archives     pack many replays, one after another
  remcoder verify archives/*.{EXTENSION}            restore each in memory and check, write nothing
  remcoder unpack match.dem.{EXTENSION} -o a.dem    restore the replay to a.dem
  remcoder info match.dem.{EXTENSION}               what the archive holds, without restoring it
  remcoder completions fish                  shell completions on standard output
  remcoder man                               the manual page on standard output

Files with no command:
  Each file is looked at. An archive is restored, any other file is packed
  with the balanced profile and checked. The output goes next to the input.
  Nothing else can be set this way: use the commands for that.

Several files:
  pack, unpack, verify and info take one or more files and work through them
  one after another. Every file is attempted, even after one fails. Each gets
  its own report; with more than one file a summary line ends the run.
  A directory is refused: pass the files in it, for example with dir/*.dem.

Exit codes:
  0  done
  1  failed: a file could not be read or written, or another error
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
  remcoder pack match.dem --json --threads 2

{EXPERIMENTAL}
The tool never deletes or changes the original."
    )
}

fn unpack_examples() -> String {
    format!(
        "\
Examples:
  remcoder unpack match.dem.{EXTENSION} -o restored.dem
  remcoder unpack archives/*.{EXTENSION} --out-dir restored
  remcoder unpack match.dem.{EXTENSION} --json"
    )
}

fn verify_examples() -> String {
    format!(
        "\
Examples:
  remcoder verify match.dem.{EXTENSION}
  remcoder verify archives/*.{EXTENSION}
  remcoder verify archives/*.{EXTENSION} --json"
    )
}

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = examples(),
    args_conflicts_with_subcommands = true,
    arg_required_else_help = true
)]
struct Cli {
    #[arg(
        value_name = "FILE",
        help = "Files to restore if they are archives, or else to pack with the balanced profile \
                and check. Each output goes next to its file"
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
                      it is and the breakdown says how much that was. The input is only read: \
                      the tool never deletes or changes it. The archive format is experimental.",
        after_help = pack_examples()
    )]
    Pack {
        #[arg(
            required = true,
            value_name = "FILE",
            help = "Files to pack, one or more"
        )]
        files: Vec<PathBuf>,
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
            short,
            long,
            conflicts_with = "out_dir",
            help = format!(
                "Archive to write [default: <FILE>.{EXTENSION}]. Only with a single FILE. \
                 Never overwritten"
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
    },
    #[command(
        about = "Restore the original files and check their size and SHA-256",
        after_help = unpack_examples()
    )]
    Unpack {
        #[arg(
            required = true,
            value_name = "ARCHIVE",
            help = "Archives to restore, one or more"
        )]
        archives: Vec<PathBuf>,
        #[arg(
            short,
            long,
            conflicts_with = "out_dir",
            help = format!(
                "File to write [default: <ARCHIVE> without \".{EXTENSION}\"]. Only with a \
                 single ARCHIVE. Never overwritten"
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
    },
    #[command(
        about = "Restore archives in memory and check size and SHA-256; write nothing",
        after_help = verify_examples()
    )]
    Verify {
        #[arg(
            required = true,
            value_name = "ARCHIVE",
            help = "Archives to check, one or more"
        )]
        archives: Vec<PathBuf>,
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
            required = true,
            value_name = "ARCHIVE",
            help = "Archives to describe, one or more"
        )]
        archives: Vec<PathBuf>,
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
#[error(
    "{} is a directory; pass the files in it instead, for example {}/*",
    .0.display(),
    .0.display()
)]
struct IsDirectory(PathBuf);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Done,
    Exists,
    Failed,
    Damaged,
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
        }
    }
}

struct Done {
    read: u64,
    written: u64,
    text: String,
    json: Value,
}

struct Batch {
    json: bool,
    several_files: bool,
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
        let outcome = bare(&cli.files);
        wait_for_enter_if_the_console_window_is_our_own();
        return outcome;
    };
    match command {
        Command::Pack {
            files,
            profile,
            no_verify,
            output,
            out_dir,
            level,
            json,
            threads,
        } => {
            if output.is_some() && files.len() > 1 {
                usage_error("--output names one archive; use --out-dir with several files");
            }
            set_threads(threads)?;
            let options = PackOptions {
                level: level.into(),
                profile: profile.into(),
                verify: !no_verify,
                ..PackOptions::default()
            };
            let batch = Batch {
                json,
                several_files: files.len() > 1,
            };
            batch.each(&files, |file| {
                let target = match (&output, &out_dir) {
                    (Some(output), _) => output.clone(),
                    (None, dir) => beside_or_in(file, dir.as_deref(), with_extension)?,
                };
                pack_one(file, &target, &options)
            })
        }
        Command::Unpack {
            archives,
            output,
            out_dir,
            json,
            threads,
        } => {
            if output.is_some() && archives.len() > 1 {
                usage_error("--output names one file; use --out-dir with several archives");
            }
            set_threads(threads)?;
            let batch = Batch {
                json,
                several_files: archives.len() > 1,
            };
            batch.each(&archives, |archive| {
                let target = match (&output, &out_dir) {
                    (Some(output), _) => output.clone(),
                    (None, dir) => beside_or_in(archive, dir.as_deref(), without_extension)?,
                };
                unpack_one(archive, &target)
            })
        }
        Command::Verify {
            archives,
            json,
            threads,
        } => {
            set_threads(threads)?;
            let batch = Batch {
                json,
                several_files: archives.len() > 1,
            };
            batch.each(&archives, verify_one)
        }
        Command::Info { archives, json } => {
            let batch = Batch {
                json,
                several_files: archives.len() > 1,
            };
            batch.each(&archives, info_one)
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

fn bare(files: &[PathBuf]) -> Result<Outcome> {
    let options = PackOptions::default();
    let batch = Batch {
        json: false,
        several_files: files.len() > 1,
    };
    batch.each(files, |file| {
        if is_archive(file)? {
            unpack_one(file, &beside_or_in(file, None, without_extension)?)
        } else {
            pack_one(file, &beside_or_in(file, None, with_extension)?, &options)
        }
    })
}

fn is_archive(path: &Path) -> Result<bool> {
    if path.is_dir() {
        bail!(IsDirectory(path.to_path_buf()));
    }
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
    let mut stdout = io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Ok(()) => Ok(Printed::Yes),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(Printed::ReaderGone),
        Err(error) => Err(error).context("writing to standard output"),
    }
}

impl Batch {
    fn each(
        &self,
        files: &[PathBuf],
        mut work_on_one_file_failing_alone: impl FnMut(&Path) -> Result<Done>,
    ) -> Result<Outcome> {
        let (mut done, mut failed, mut read, mut written) = (0u64, 0u64, 0u64, 0u64);
        let mut worst = Outcome::Done;
        for file in files {
            let report = match work_on_one_file_failing_alone(file) {
                Ok(d) => {
                    done += 1;
                    read += d.read;
                    written += d.written;
                    if self.json {
                        format!("{}\n", d.json)
                    } else if self.several_files {
                        format!("== {}\n{}", file.display(), d.text)
                    } else {
                        d.text
                    }
                }
                Err(error) => {
                    failed += 1;
                    let outcome = Outcome::of(&error);
                    worst = worst.max(outcome);
                    eprintln!("error: {error:#}");
                    if self.json {
                        let failure = json!({
                            "input": file.display().to_string(),
                            "ok": false,
                            "error": format!("{error:#}"),
                            "exit_code": outcome.code(),
                        });
                        format!("{failure}\n")
                    } else {
                        String::new()
                    }
                }
            };
            if let Printed::ReaderGone = print(report.as_bytes())? {
                return Ok(worst);
            }
        }
        if self.several_files {
            let summary = format!(
                "{} files: {done} done, {failed} failed; read {read} bytes, wrote {written} bytes",
                files.len()
            );
            let json_lines_stay_alone_on_standard_output = self.json;
            if json_lines_stay_alone_on_standard_output {
                eprintln!("{summary}");
            } else {
                print(format!("{summary}\n").as_bytes())?;
            }
        }
        Ok(worst)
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

fn pack_one(file: &Path, output: &Path, options: &PackOptions<'_>) -> Result<Done> {
    refuse_existing_before_the_work_starts(output)?;
    let input = read(file)?;
    let Packed { archive, report } = with_spinner_on_terminal(
        format!("packing {} ({} bytes)", file.display(), input.len()),
        || archive::pack(&input, options),
    )
    .with_context(|| format!("packing {}", file.display()))?;
    write_new(output, &archive)?;
    warn_on_standard_error_of_levels_that_failed(&report);
    Ok(Done {
        read: input.len() as u64,
        written: archive.len() as u64,
        text: format!("{report}\nwrote {}\n", output.display()),
        json: pack_json(file, output, &report),
    })
}

fn unpack_one(archive: &Path, output: &Path) -> Result<Done> {
    refuse_existing_before_the_work_starts(output)?;
    let (read, file) = restore(archive)?;
    write_new(output, &file)?;
    let sha = hex(&Sha256::digest(&file));
    Ok(Done {
        read,
        written: file.len() as u64,
        text: format!(
            "restored {} bytes  sha256 {sha}\nwrote {}\n",
            file.len(),
            output.display()
        ),
        json: json!({
            "input": archive.display().to_string(),
            "ok": true,
            "output": output.display().to_string(),
            "restored_bytes": file.len(),
            "sha256": sha,
        }),
    })
}

fn verify_one(archive: &Path) -> Result<Done> {
    let (read, file) = restore(archive)?;
    let sha = hex(&Sha256::digest(&file));
    Ok(Done {
        read,
        written: 0,
        text: format!("ok: restores to {} bytes  sha256 {sha}\n", file.len()),
        json: json!({
            "input": archive.display().to_string(),
            "ok": true,
            "restored_bytes": file.len(),
            "sha256": sha,
        }),
    })
}

fn info_one(archive: &Path) -> Result<Done> {
    let bytes = read(archive)?;
    let info =
        archive::inspect(&bytes).with_context(|| format!("reading {}", archive.display()))?;
    Ok(Done {
        read: bytes.len() as u64,
        written: 0,
        text: info_text(&info),
        json: info_json(archive, &info),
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
    if path.is_dir() {
        bail!(IsDirectory(path.to_path_buf()));
    }
    fs::read(path).with_context(|| format!("reading {}", path.display()))
}

fn restore(archive: &Path) -> Result<(u64, Vec<u8>)> {
    let bytes = read(archive)?;
    let file = with_spinner_on_terminal(format!("restoring {}", archive.display()), || {
        archive::unpack(&bytes)
    })
    .with_context(|| format!("restoring {}", archive.display()))?;
    Ok((bytes.len() as u64, file))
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

fn pack_json(input: &Path, output: &Path, report: &Report) -> Value {
    let counts = &report.counts;
    let (side_raw, side_coded) = report.snappy_side();
    json!({
        "input": input.display().to_string(),
        "ok": true,
        "output": output.display().to_string(),
        "format": "experimental",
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

fn info_json(archive: &Path, info: &Info) -> Value {
    json!({
        "input": archive.display().to_string(),
        "ok": true,
        "archive": archive.display().to_string(),
        "format": "experimental",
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

fn info_text(info: &Info) -> String {
    let verified = if info.verified {
        "yes, restored and compared by pack"
    } else {
        "NO: packed with --no-verify; run verify before trusting it"
    };
    let mut text = format!(
        "original  {:>12} bytes  sha256 {}\narchive   {:>12} bytes\nlevel     {}\nprofile   {}\nverified  {verified}\nformat    experimental\nwritten   by version {}\n\n{:<26}{:>9}{:>13}{:>13}\n",
        info.original,
        hex(&info.sha256),
        info.archive,
        info.level.name(),
        info.profile.name(),
        info.written_by,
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
