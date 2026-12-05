use core::fmt;
use core::{
    error::Error,
    fmt::{Debug, Display},
    str::FromStr,
};

#[cfg(feature = "highlight")]
use alloc::rc::Rc;
use alloc::{string::ToString, vec::Vec};
#[cfg(feature = "highlight")]
use core::cell::RefCell;
use nami::impl_constant;
#[cfg(feature = "highlight")]
use syntect::{
    highlighting::{Theme, ThemeSet},
    parsing::{SyntaxReference, SyntaxSet},
};
#[cfg(feature = "highlight")]
use two_face::syntax::extra_newlines;
#[cfg(feature = "highlight")]
use waterui_color::ColorScheme;
use waterui_color::Srgb;

use crate::styled::{Style, StyledStr};

/// A trait for syntax highlighting implementations.
pub trait Highlighter: Send + Sync {
    /// Highlights the given text and returns a vector of chunks with colors.
    fn highlight<'a>(&mut self, language: Language, text: &'a str) -> Vec<HighlightChunk<'a>>;
}

fn chunks_to_styled(chunks: Vec<HighlightChunk<'_>>) -> StyledStr {
    chunks.into_iter().fold(StyledStr::empty(), |mut s, chunk| {
        s.push(
            chunk.text.to_string(),
            Style::default().foreground(chunk.color),
        );
        s
    })
}

/// Highlights text using the given highlighter.
pub fn highlight_text(
    language: Language,
    text: &str,
    highlighter: &mut impl Highlighter,
) -> StyledStr {
    // TODO: use async thread pool
    chunks_to_styled(highlighter.highlight(language, text))
}

/// Lowercases an ASCII identifier at compile time.
const fn ascii_lowercase<const N: usize>(s: &str) -> [u8; N] {
    let bytes = s.as_bytes();
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        out[i] = bytes[i].to_ascii_lowercase();
        i += 1;
    }
    out
}

macro_rules! languages {
    ($($ident:ident => $ext:literal),* $(,)?) => {
        /// Supported programming languages for syntax highlighting.
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[non_exhaustive]
        pub enum Language {
            $(
                #[doc = stringify!($ident)]
                $ident,
            )*
        }

        impl Language {
            /// Returns the file extension associated with this language.
            #[must_use]
            pub const fn extension(&self) -> &'static str {
                match self {
                    $(Self::$ident => $ext,)*
                }
            }

            /// Returns the token name for this language (lowercase).
            #[must_use]
            pub const fn token(&self) -> &'static str {
                match self {
                    $(Self::$ident => const {
                        const BYTES: [u8; stringify!($ident).len()] =
                            ascii_lowercase(stringify!($ident));
                        match core::str::from_utf8(&BYTES) {
                            Ok(token) => token,
                            Err(_) => panic!("ASCII-lowercased identifier is valid UTF-8"),
                        }
                    },)*
                }
            }
        }

        impl fmt::Display for Language {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(Self::$ident => write!(f, stringify!($ident)),)*
                }
            }
        }

        impl FromStr for Language {
            type Err = ParseLanguageError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let s_lower = s.to_lowercase();
                $(
                    if s_lower == stringify!($ident).to_lowercase() || s_lower == $ext {
                        return Ok(Self::$ident);
                    }
                )*
                // Additional aliases
                match s_lower.as_str() {
                    "c++" | "cxx" => Ok(Self::Cpp),
                    "c#" => Ok(Self::CSharp),
                    "obj-c" | "objc" => Ok(Self::ObjectiveC),
                    "shell" => Ok(Self::Bash),
                    "yml" => Ok(Self::Yaml),
                    "text" => Ok(Self::Plaintext),
                    _ => Err(ParseLanguageError),
                }
            }
        }
    };
}

languages!(
    Plaintext => "txt",
    Bash => "sh",
    C => "c",
    Cpp => "cpp",
    CSharp => "cs",
    Css => "css",
    Clojure => "clj",
    D => "d",
    Diff => "diff",
    Erlang => "erl",
    Go => "go",
    Haskell => "hs",
    Html => "html",
    Java => "java",
    Javascript => "js",
    Json => "json",
    Kotlin => "kt",
    Latex => "tex",
    Lisp => "lisp",
    Lua => "lua",
    Makefile => "makefile",
    Markdown => "md",
    ObjectiveC => "m",
    OCaml => "ml",
    Pascal => "pas",
    Perl => "pl",
    Php => "php",
    Python => "py",
    R => "r",
    Ruby => "rb",
    Rust => "rs",
    Scala => "scala",
    Sql => "sql",
    Swift => "swift",
    Toml => "toml",
    Typescript => "ts",
    Xml => "xml",
    Yaml => "yaml",
    Zig => "zig",
);

impl_constant!(Language);

/// Error returned when a language token cannot be parsed.
#[derive(Debug)]
#[non_exhaustive]
pub struct ParseLanguageError;

impl Display for ParseLanguageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Failed to parse language")
    }
}

impl Error for ParseLanguageError {}

/// Lets [`code`](crate::code) take the fence's token as written — `"rust"`,
/// `"c++"`, `"yml"` — through its `TryInto<Language>` argument.
impl TryFrom<&str> for Language {
    type Error = ParseLanguageError;

    fn try_from(token: &str) -> Result<Self, Self::Error> {
        token.parse()
    }
}

/// Default syntax highlighter implementation using the syntect library.
#[cfg(feature = "highlight")]
pub struct DefaultHighlighter {
    syntax_set: SyntaxSet,
    theme: Theme,
    /// The theme's own text colour, for chunks the grammar assigns no scope.
    foreground: Srgb,
}

#[cfg(feature = "highlight")]
impl Debug for DefaultHighlighter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DefaultHighlighter").finish()
    }
}

#[cfg(feature = "highlight")]
fn load_theme(theme_set: &ThemeSet, scheme: ColorScheme) -> (Theme, Srgb) {
    let name = match scheme {
        ColorScheme::Light => "base16-ocean.light",
        ColorScheme::Dark => "base16-ocean.dark",
    };
    let theme = theme_set.themes[name].clone();
    let foreground = theme
        .settings
        .foreground
        .map(|color| Srgb::new_u8(color.r, color.g, color.b))
        .expect("syntect's bundled base16-ocean themes declare a default foreground");
    (theme, foreground)
}

#[cfg(feature = "highlight")]
fn find_syntax<'a>(syntax_set: &'a SyntaxSet, language: &Language) -> &'a SyntaxReference {
    syntax_set
        .find_syntax_by_extension(language.extension())
        .unwrap_or_else(|| syntax_set.find_syntax_plain_text())
}

#[cfg(feature = "highlight")]
fn highlight_with<'a>(
    syntax_set: &SyntaxSet,
    theme: &Theme,
    foreground: Srgb,
    language: &Language,
    text: &'a str,
) -> Vec<HighlightChunk<'a>> {
    use syntect::easy::HighlightLines;

    let syntax = find_syntax(syntax_set, language);
    let mut h = HighlightLines::new(syntax, theme);
    let mut chunks = Vec::new();

    // The syntax set is in newlines mode: each line keeps its ending so
    // scopes that close at the newline (line comments) do not leak.
    for line in text.split_inclusive('\n') {
        let Ok(ranges) = h.highlight_line(line, syntax_set) else {
            // Fallback: return the whole line with default color
            chunks.push(HighlightChunk {
                text: line,
                color: foreground,
            });
            continue;
        };

        for (style, text_slice) in ranges {
            let color = Srgb::new_u8(style.foreground.r, style.foreground.g, style.foreground.b);
            chunks.push(HighlightChunk {
                text: text_slice,
                color,
            });
        }
    }

    chunks
}

#[cfg(feature = "highlight")]
struct LoadedHighlight {
    syntax_set: SyntaxSet,
    light: (Theme, Srgb),
    dark: (Theme, Srgb),
}

/// Lazily initialized syntect syntax and theme cache shared across code blocks
/// through [`Environment`](waterui_core::Environment).
#[cfg(feature = "highlight")]
#[derive(Clone, Default)]
pub struct HighlightCache {
    loaded: Rc<RefCell<Option<LoadedHighlight>>>,
}

#[cfg(feature = "highlight")]
impl Debug for HighlightCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HighlightCache").finish()
    }
}

#[cfg(feature = "highlight")]
impl HighlightCache {
    /// Creates an empty lazy cache; grammars load only on first highlight.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Highlights `text` in `language` for `scheme`, loading the bundled
    /// syntect syntax and theme sets at most once for this cache.
    ///
    /// # Panics
    ///
    /// Panics if the bundled syntect theme declares no default foreground.
    #[must_use]
    pub fn highlight_text(
        &self,
        language: &Language,
        text: &str,
        scheme: ColorScheme,
    ) -> StyledStr {
        let mut slot = self.loaded.borrow_mut();
        let loaded = slot.get_or_insert_with(|| {
            let syntax_set = extra_newlines();
            let theme_set = ThemeSet::load_defaults();
            let light = load_theme(&theme_set, ColorScheme::Light);
            let dark = load_theme(&theme_set, ColorScheme::Dark);
            LoadedHighlight {
                syntax_set,
                light,
                dark,
            }
        });
        let (theme, foreground) = match scheme {
            ColorScheme::Light => (&loaded.light.0, loaded.light.1),
            ColorScheme::Dark => (&loaded.dark.0, loaded.dark.1),
        };
        chunks_to_styled(highlight_with(
            &loaded.syntax_set,
            theme,
            foreground,
            language,
            text,
        ))
    }
}

#[cfg(feature = "highlight")]
impl DefaultHighlighter {
    /// Creates a highlighter backed by syntect with extended syntax support,
    /// using the palette that reads against a light or a dark surface.
    ///
    /// # Panics
    ///
    /// Panics if the bundled syntect theme declares no default foreground.
    #[must_use]
    pub fn new(scheme: ColorScheme) -> Self {
        // Use two-face's extended syntax set which includes Swift and many more languages
        let syntax_set = extra_newlines();
        let theme_set = ThemeSet::load_defaults();
        let (theme, foreground) = load_theme(&theme_set, scheme);
        Self {
            syntax_set,
            theme,
            foreground,
        }
    }
}

#[cfg(feature = "highlight")]
impl Highlighter for DefaultHighlighter {
    fn highlight<'a>(&mut self, language: Language, text: &'a str) -> Vec<HighlightChunk<'a>> {
        highlight_with(
            &self.syntax_set,
            &self.theme,
            self.foreground,
            &language,
            text,
        )
    }
}

/// A chunk of highlighted text with an associated color.
#[derive(Debug)]
#[non_exhaustive]
pub struct HighlightChunk<'a> {
    /// The text content.
    text: &'a str,
    /// The color for this chunk.
    color: Srgb,
}

impl<'a> HighlightChunk<'a> {
    /// The text content.
    #[must_use]
    pub const fn text(&self) -> &'a str {
        self.text
    }

    /// The color for this chunk.
    #[must_use]
    pub const fn color(&self) -> Srgb {
        self.color
    }
}

impl HighlightChunk<'_> {
    /// Converts this chunk into a styled string.
    #[must_use]
    pub fn attributed(self) -> StyledStr {
        StyledStr::from(self.text.to_string()).foreground(self.color)
    }
}

#[cfg(all(test, feature = "highlight"))]
mod tests {
    use super::*;

    #[test]
    fn test_swift_syntax_exists() {
        let syntax_set = extra_newlines();
        let swift_syntax = syntax_set.find_syntax_by_extension("swift");
        assert!(
            swift_syntax.is_some(),
            "Swift syntax should exist in two-face"
        );
    }

    #[test]
    fn test_swift_highlighting() {
        let mut highlighter = DefaultHighlighter::new(ColorScheme::Dark);
        let code = "import SwiftUI\nstruct ContentView: View { }";
        let chunks = highlighter.highlight(Language::Swift, code);
        // Should have multiple chunks with different colors (not all plain text)
        assert!(chunks.len() > 1, "Swift code should be tokenized");
    }

    #[test]
    fn palette_follows_the_colour_scheme() {
        let code = "import SwiftUI\nstruct ContentView: View { }";
        let colours = |scheme| {
            DefaultHighlighter::new(scheme)
                .highlight(Language::Swift, code)
                .into_iter()
                .map(|chunk| chunk.color)
                .collect::<Vec<_>>()
        };
        assert_ne!(
            colours(ColorScheme::Light),
            colours(ColorScheme::Dark),
            "a light surface and a dark surface need different ink"
        );
    }

    #[test]
    fn highlight_cache_matches_default_highlighter() {
        let code = "fn main() {\n    println!(\"hello\");\n}\n";
        let cache = HighlightCache::new();
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let expected =
                highlight_text(Language::Rust, code, &mut DefaultHighlighter::new(scheme));
            let actual = cache.highlight_text(&Language::Rust, code, scheme);
            assert_eq!(actual.to_plain(), expected.to_plain());
            assert_eq!(actual.chunks().len(), expected.chunks().len());
            for ((actual_text, actual_style), (expected_text, expected_style)) in
                actual.chunks().iter().zip(expected.chunks())
            {
                assert_eq!(actual_text, expected_text);
                assert_eq!(
                    alloc::format!("{actual_style:?}"),
                    alloc::format!("{expected_style:?}"),
                );
            }
        }
    }
}
