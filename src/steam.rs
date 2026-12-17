use std::fmt;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Chars;

pub const DEADLOCK_APP_ID: u32 = 1422450;

const WINDOWS_DEFAULT_STEAM: &str = r"C:\Program Files (x86)\Steam";
const UNIX_STEAM_FOLDERS_IN_HOME: [&str; 3] = [
    ".local/share/Steam",
    ".steam/steam",
    ".var/app/com.valvesoftware.Steam/.local/share/Steam",
];

pub enum Environment {
    Unix {
        home: Option<PathBuf>,
    },
    Windows {
        steam_path_in_registry: Option<PathBuf>,
    },
}

pub trait Files {
    fn read_to_string(&self, path: &Path) -> Option<String>;
    fn is_file(&self, path: &Path) -> bool;
    fn is_dir(&self, path: &Path) -> bool;
}

pub struct OnDisk;

impl Files for OnDisk {
    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct NotFound {
    pub looked_for: Vec<PathBuf>,
}

impl std::error::Error for NotFound {}

impl fmt::Display for NotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.looked_for.is_empty() {
            return write!(
                f,
                "the Deadlock replays folder was not found: there is no home folder to look for Steam in"
            );
        }
        write!(f, "the Deadlock replays folder was not found. Looked for:")?;
        self.looked_for
            .iter()
            .try_for_each(|path| write!(f, "\n  {}", path.display()))
    }
}

pub fn steam_folders(environment: &Environment) -> Vec<PathBuf> {
    match environment {
        Environment::Unix { home: None } => Vec::new(),
        Environment::Unix { home: Some(home) } => UNIX_STEAM_FOLDERS_IN_HOME
            .iter()
            .map(|folder| home.join(folder))
            .collect(),
        Environment::Windows {
            steam_path_in_registry,
        } => without_repeats(
            steam_path_in_registry
                .iter()
                .cloned()
                .chain([PathBuf::from(WINDOWS_DEFAULT_STEAM)]),
        ),
    }
}

pub fn deadlock_replays(
    environment: &Environment,
    files: &impl Files,
) -> Result<PathBuf, NotFound> {
    let mut looked_for = Vec::new();
    let mut libraries = Vec::new();
    for steam in steam_folders(environment) {
        let list = steam.join("steamapps").join("libraryfolders.vdf");
        match files.read_to_string(&list) {
            Some(vdf) => libraries.extend(library_folders(&vdf).into_iter().chain([steam])),
            None => looked_for.push(list),
        }
    }
    for library in without_repeats(libraries) {
        let steamapps = library.join("steamapps");
        let manifest = steamapps.join(format!("appmanifest_{DEADLOCK_APP_ID}.acf"));
        let replays = steamapps
            .join("common")
            .join("Deadlock")
            .join("game")
            .join("citadel")
            .join("replays");
        if !files.is_file(&manifest) {
            looked_for.push(manifest);
        } else if !files.is_dir(&replays) {
            looked_for.push(replays);
        } else {
            return Ok(replays);
        }
    }
    Err(NotFound { looked_for })
}

fn without_repeats(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    paths.into_iter().fold(Vec::new(), |mut kept, path| {
        if !kept.contains(&path) {
            kept.push(path);
        }
        kept
    })
}

pub fn library_folders(vdf: &str) -> Vec<PathBuf> {
    const DEPTH_OF_A_LIBRARY: usize = 2;
    let mut depth = 0usize;
    let mut key: Option<String> = None;
    let mut folders = Vec::new();
    for token in tokens(vdf) {
        match token {
            Token::Open => {
                depth += 1;
                key = None;
            }
            Token::Close => {
                depth = depth.saturating_sub(1);
                key = None;
            }
            Token::Text(text) => match key.take() {
                None => key = Some(text),
                Some(name) if depth == DEPTH_OF_A_LIBRARY && name.eq_ignore_ascii_case("path") => {
                    folders.push(PathBuf::from(text));
                }
                Some(_) => {}
            },
        }
    }
    folders
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Open,
    Close,
    Text(String),
}

fn tokens(vdf: &str) -> Vec<Token> {
    let mut chars = vdf.chars().peekable();
    let mut tokens = Vec::new();
    while let Some(c) = chars.next() {
        match c {
            '{' => tokens.push(Token::Open),
            '}' => tokens.push(Token::Close),
            '"' => tokens.push(Token::Text(quoted(&mut chars))),
            '/' if chars.peek() == Some(&'/') => skip_to_end_of_line(&mut chars),
            c if c.is_whitespace() => {}
            c => tokens.push(Token::Text(unquoted(c, &mut chars))),
        }
    }
    tokens
}

fn quoted(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut text = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some(escaped) => text.push(escaped),
                None => break,
            },
            c => text.push(c),
        }
    }
    text
}

fn unquoted(first: char, chars: &mut Peekable<Chars<'_>>) -> String {
    let mut text = String::from(first);
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || matches!(c, '{' | '}' | '"') {
            break;
        }
        text.push(c);
        chars.next();
    }
    text
}

fn skip_to_end_of_line(chars: &mut Peekable<Chars<'_>>) {
    for c in chars.by_ref() {
        if c == '\n' {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(Default)]
    struct Tree {
        files: BTreeMap<PathBuf, String>,
        folders: BTreeSet<PathBuf>,
    }

    impl Tree {
        fn file(mut self, path: impl Into<PathBuf>, text: &str) -> Tree {
            self.files.insert(path.into(), text.to_owned());
            self
        }

        fn folder(mut self, path: impl Into<PathBuf>) -> Tree {
            self.folders.insert(path.into());
            self
        }

        fn steam(self, steam: &Path, libraries: &[&Path]) -> Tree {
            self.file(
                steam.join("steamapps").join("libraryfolders.vdf"),
                &library_list(libraries),
            )
        }

        fn deadlock_in(self, library: &Path) -> Tree {
            self.file(manifest_in(library), "\"AppState\" { }")
                .folder(replays_in(library))
        }
    }

    impl Files for Tree {
        fn read_to_string(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }

        fn is_file(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }

        fn is_dir(&self, path: &Path) -> bool {
            self.folders.contains(path)
        }
    }

    fn library_list(libraries: &[&Path]) -> String {
        let entries: String = libraries
            .iter()
            .enumerate()
            .map(|(number, library)| {
                let escaped = library.display().to_string().replace('\\', "\\\\");
                format!(
                    "\t\"{number}\"\n\t{{\n\t\t\"path\"\t\t\"{escaped}\"\n\t\t\"label\"\t\t\"\"\n\t\t\"contentid\"\t\t\"7\"\n\t\t\"totalsize\"\t\t\"0\"\n\t\t\"apps\"\n\t\t{{\n\t\t\t\"228980\"\t\t\"1078463\"\n\t\t}}\n\t}}\n"
                )
            })
            .collect();
        format!("\"libraryfolders\"\n{{\n{entries}}}\n")
    }

    fn manifest_in(library: &Path) -> PathBuf {
        library
            .join("steamapps")
            .join(format!("appmanifest_{DEADLOCK_APP_ID}.acf"))
    }

    fn replays_in(library: &Path) -> PathBuf {
        library.join("steamapps/common/Deadlock/game/citadel/replays")
    }

    fn unix(home: &str) -> Environment {
        Environment::Unix {
            home: Some(PathBuf::from(home)),
        }
    }

    #[test]
    fn finds_the_replays_in_the_default_linux_steam_folder() {
        let steam = Path::new("/home/player/.local/share/Steam");
        let tree = Tree::default().steam(steam, &[steam]).deadlock_in(steam);
        assert_eq!(
            deadlock_replays(&unix("/home/player"), &tree),
            Ok(replays_in(steam))
        );
    }

    #[test]
    fn finds_the_replays_in_the_flatpak_steam_folder() {
        let steam = Path::new("/home/player/.var/app/com.valvesoftware.Steam/.local/share/Steam");
        let tree = Tree::default().steam(steam, &[steam]).deadlock_in(steam);
        assert_eq!(
            deadlock_replays(&unix("/home/player"), &tree),
            Ok(replays_in(steam))
        );
    }

    #[test]
    fn finds_the_game_in_a_second_library() {
        let steam = Path::new("/home/player/.steam/steam");
        let games = Path::new("/mnt/games/SteamLibrary");
        let tree = Tree::default()
            .steam(steam, &[steam, games])
            .file(
                manifest_in(steam).with_file_name("appmanifest_228980.acf"),
                "",
            )
            .deadlock_in(games);
        assert_eq!(
            deadlock_replays(&unix("/home/player"), &tree),
            Ok(replays_in(games))
        );
    }

    #[test]
    fn lists_every_place_it_looked_when_the_game_is_not_installed() {
        let steam = Path::new("/home/player/.local/share/Steam");
        let games = Path::new("/mnt/games/SteamLibrary");
        let tree = Tree::default().steam(steam, &[steam, games]);
        let not_found = deadlock_replays(&unix("/home/player"), &tree);
        let looked_for = vec![
            PathBuf::from("/home/player/.steam/steam/steamapps/libraryfolders.vdf"),
            PathBuf::from(
                "/home/player/.var/app/com.valvesoftware.Steam/.local/share/Steam/steamapps/libraryfolders.vdf",
            ),
            manifest_in(steam),
            manifest_in(games),
        ];
        assert_eq!(not_found, Err(NotFound { looked_for }));
        let message = not_found.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(message.starts_with("the Deadlock replays folder was not found. Looked for:\n  "));
        assert!(message.contains("/mnt/games/SteamLibrary/steamapps/appmanifest_1422450.acf"));
    }

    #[test]
    fn an_installed_game_without_a_replays_folder_is_not_found() {
        let steam = Path::new("/home/player/.local/share/Steam");
        let tree = Tree::default()
            .steam(steam, &[steam])
            .file(manifest_in(steam), "");
        let not_found = deadlock_replays(&unix("/home/player"), &tree);
        assert!(not_found.is_err_and(|e| e.looked_for.contains(&replays_in(steam))));
    }

    #[test]
    fn without_a_home_folder_there_is_nowhere_to_look() {
        let not_found = deadlock_replays(&Environment::Unix { home: None }, &Tree::default());
        assert_eq!(
            not_found,
            Err(NotFound {
                looked_for: Vec::new()
            })
        );
        assert!(not_found.is_err_and(|e| e.to_string().contains("no home folder")));
    }

    #[test]
    fn finds_the_game_in_a_windows_library_on_another_drive() {
        let steam = Path::new(WINDOWS_DEFAULT_STEAM);
        let games = Path::new(r"D:\SteamLibrary");
        let tree = Tree::default()
            .steam(steam, &[steam, games])
            .deadlock_in(games);
        let environment = Environment::Windows {
            steam_path_in_registry: None,
        };
        assert_eq!(deadlock_replays(&environment, &tree), Ok(replays_in(games)));
    }

    #[test]
    fn the_steam_path_in_the_windows_registry_comes_first() {
        let moved = Path::new("e:/steam");
        let environment = Environment::Windows {
            steam_path_in_registry: Some(moved.to_path_buf()),
        };
        assert_eq!(
            steam_folders(&environment),
            [moved, Path::new(WINDOWS_DEFAULT_STEAM)]
        );
        let tree = Tree::default().steam(moved, &[moved]).deadlock_in(moved);
        assert_eq!(deadlock_replays(&environment, &tree), Ok(replays_in(moved)));
        let default_named_twice = Environment::Windows {
            steam_path_in_registry: Some(PathBuf::from(WINDOWS_DEFAULT_STEAM)),
        };
        assert_eq!(steam_folders(&default_named_twice).len(), 1);
    }

    #[test]
    fn library_paths_are_unescaped_and_other_keys_ignored() {
        let vdf = r#"
            // written by Steam
            "libraryfolders"
            {
                "0"
                {
                    "path"    "C:\\Program Files (x86)\\Steam"
                    "apps" { "path" "not a library" }
                }
                "1" { "PATH" "/mnt/a \"quoted\" name" "label" "path" }
            }
        "#;
        assert_eq!(
            library_folders(vdf),
            [
                PathBuf::from(r"C:\Program Files (x86)\Steam"),
                PathBuf::from("/mnt/a \"quoted\" name"),
            ]
        );
        assert_eq!(library_folders(""), Vec::<PathBuf>::new());
        assert_eq!(
            library_folders("\"libraryfolders\" { \"0\" { \"path\""),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn unquoted_words_and_braces_are_tokens() {
        assert_eq!(
            tokens("key{value}\"a b\""),
            [
                Token::Text("key".into()),
                Token::Open,
                Token::Text("value".into()),
                Token::Close,
                Token::Text("a b".into()),
            ]
        );
    }
}
