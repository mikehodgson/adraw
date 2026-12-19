use crate::image_export::{self, Format};
use ansi_core::{encoding::Encoding, file_io};
use eframe::egui::FontDefinitions;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub const USAGE: &str = "\
Usage: adraw [--utf8] [FILE]
       adraw (--png | --jpeg | --webp) [--utf8] FILE...

Without --png, --jpeg, or --webp, open the editor, optionally loading FILE.

With --png, --jpeg, or --webp, convert ANSI or MECCA art to rendered images without
opening the editor. Each image is written beside its source with the same name
and a .png, .jpg, or .webp extension, replacing an existing image of that name.

Options:
  --png       Convert to PNG
  --jpeg      Convert to JPEG (alias: --jpg)
  --webp      Convert to lossless WebP
  --utf8      Read ANSI input as UTF-8 instead of CP437
  -h, --help  Show this help";

#[derive(Debug, PartialEq)]
pub enum Command {
    Edit {
        path: Option<PathBuf>,
        encoding: Encoding,
    },
    Help,
    Convert {
        format: Format,
        encoding: Encoding,
        inputs: Vec<PathBuf>,
    },
    Mcp {
        root: PathBuf,
    },
}

pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut format = None;
    let mut encoding = Encoding::Cp437;
    let mut mcp = false;
    let mut mcp_root = None;
    let mut inputs = Vec::new();
    let mut options = true;
    let mut args = args.into_iter().peekable();
    while let Some(arg) = args.next() {
        if options {
            match arg.to_str() {
                Some("-h" | "--help") => return Ok(Command::Help),
                Some("--") => {
                    options = false;
                    continue;
                }
                Some("--mcp") => {
                    mcp = true;
                    continue;
                }
                Some("--mcp-root") => {
                    if mcp_root.is_some() {
                        return Err("Specify --mcp-root only once.".into());
                    }
                    let root = args.next().ok_or("--mcp-root requires a directory.")?;
                    if root.is_empty() {
                        return Err("--mcp-root requires a directory.".into());
                    }
                    mcp_root = Some(PathBuf::from(root));
                    continue;
                }
                Some(flag @ ("--png" | "--jpeg" | "--jpg" | "--webp")) => {
                    let requested = match flag {
                        "--png" => Format::Png,
                        "--webp" => Format::WebP,
                        _ => Format::Jpeg,
                    };
                    if format.is_some_and(|format| format != requested) {
                        return Err("Choose only one of --png, --jpeg, or --webp.".into());
                    }
                    format = Some(requested);
                    continue;
                }
                Some("--utf8") => {
                    encoding = Encoding::Utf8;
                    continue;
                }
                Some(flag) if flag.starts_with('-') && flag.len() > 1 => {
                    return Err(format!("Unknown option {flag}."));
                }
                _ => {}
            }
        }
        inputs.push(PathBuf::from(arg));
    }
    if mcp {
        if format.is_some() || !inputs.is_empty() || encoding != Encoding::Cp437 {
            return Err("--mcp cannot be combined with conversion, files, or --utf8.".into());
        }
        return Ok(Command::Mcp {
            root: mcp_root.ok_or("--mcp requires --mcp-root DIRECTORY.")?,
        });
    }
    if mcp_root.is_some() {
        return Err("--mcp-root can only be used with --mcp.".into());
    }
    let Some(format) = format else {
        if inputs.len() > 1 {
            return Err(
                "Open one file at a time, or add --png, --jpeg, or --webp to convert.".into(),
            );
        }
        return Ok(Command::Edit {
            path: inputs.pop(),
            encoding,
        });
    };
    if inputs.is_empty() {
        return Err("Name at least one artwork file to convert.".into());
    }
    Ok(Command::Convert {
        format,
        encoding,
        inputs,
    })
}

pub fn output_path(input: &Path, format: Format) -> Result<PathBuf, String> {
    if input.file_stem().is_none() {
        return Err(format!("{} is not a file name.", input.display()));
    }
    let output = input.with_extension(format.extension());
    if output == input {
        return Err(format!(
            "{} already has the .{} extension; converting it would overwrite the source.",
            input.display(),
            format.extension()
        ));
    }
    Ok(output)
}

pub fn convert(
    input: &Path,
    format: Format,
    encoding: Encoding,
    definitions: FontDefinitions,
) -> Result<PathBuf, String> {
    let output = output_path(input, format)?;
    let bytes = std::fs::read(input).map_err(|error| format!("Could not read file: {error}"))?;
    let doc = file_io::load(input, &bytes, encoding)?;
    let image = image_export::render(&doc, None, definitions)?;
    image_export::save(&output, image, format)?;
    Ok(output)
}

/// Runs a non-editor command, returning the process exit code.
pub fn run(command: Result<Command, String>, definitions: FontDefinitions) -> i32 {
    let (format, encoding, inputs) = match command {
        Ok(Command::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Ok(Command::Convert {
            format,
            encoding,
            inputs,
        }) => (format, encoding, inputs),
        Ok(Command::Mcp { root }) => return crate::mcp::run(root, definitions),
        Ok(Command::Edit { .. }) => {
            eprintln!("adraw: Add --png, --jpeg, or --webp to convert files.\n\n{USAGE}");
            return 2;
        }
        Err(error) => {
            eprintln!("adraw: {error}\n\n{USAGE}");
            return 2;
        }
    };
    let mut failed = false;
    for input in inputs {
        match convert(&input, format, encoding, definitions.clone()) {
            Ok(output) => println!("{} -> {}", input.display(), output.display()),
            Err(error) => {
                eprintln!("adraw: {}: {error}", input.display());
                failed = true;
            }
        }
    }
    i32::from(failed)
}

/// Windows GUI executables have no console; reuse the launching terminal's.
#[cfg(windows)]
pub fn attach_parent_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: AttachConsole has no memory-safety preconditions; failure leaves
    // the process without a console, matching the previous behavior.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_formats_encodings_and_rejects_ambiguous_arguments() {
        assert_eq!(
            parse(args(&[])).unwrap(),
            Command::Edit {
                path: None,
                encoding: Encoding::Cp437,
            }
        );
        assert_eq!(
            parse(args(&["--", "-my screen.asc"])).unwrap(),
            Command::Edit {
                path: Some("-my screen.asc".into()),
                encoding: Encoding::Cp437,
            }
        );
        assert!(parse(args(&["a.ans", "b.ans"])).is_err());
        assert_eq!(
            parse(args(&["--png", "my-screen.ans"])).unwrap(),
            Command::Convert {
                format: Format::Png,
                encoding: Encoding::Cp437,
                inputs: vec!["my-screen.ans".into()],
            }
        );
        assert_eq!(
            parse(args(&["--jpg", "--utf8", "a.ans", "--", "--b.ans"])).unwrap(),
            Command::Convert {
                format: Format::Jpeg,
                encoding: Encoding::Utf8,
                inputs: vec!["a.ans".into(), "--b.ans".into()],
            }
        );
        assert_eq!(parse(args(&["a.ans", "--help"])).unwrap(), Command::Help);
        assert!(parse(args(&["--png", "--jpeg", "a.ans"])).is_err());
        assert!(parse(args(&["--webp", "--png", "a.ans"])).is_err());
        assert_eq!(
            parse(args(&["--webp", "a.ans"])).unwrap(),
            Command::Convert {
                format: Format::WebP,
                encoding: Encoding::Cp437,
                inputs: vec!["a.ans".into()],
            }
        );
        assert_eq!(
            parse(args(&["--mcp", "--mcp-root", "art"])).unwrap(),
            Command::Mcp { root: "art".into() }
        );
        assert!(parse(args(&["--mcp"])).is_err());
        assert!(parse(args(&["--mcp-root", "art"])).is_err());
        assert!(parse(args(&["--mcp", "--mcp-root", "art", "file.ans"])).is_err());
        assert!(parse(args(&["--gif", "a.ans"])).is_err());
        assert!(parse(args(&["--png"])).is_err());
    }

    #[test]
    fn output_keeps_the_name_and_only_changes_the_extension() {
        let dir = Path::new("art").join("my-screen.ans");
        assert_eq!(
            output_path(&dir, Format::Png).unwrap(),
            Path::new("art").join("my-screen.png")
        );
        assert_eq!(
            output_path(&dir, Format::Jpeg).unwrap(),
            Path::new("art").join("my-screen.jpg")
        );
        assert_eq!(
            output_path(Path::new("v1.2.ans"), Format::Png).unwrap(),
            Path::new("v1.2.png")
        );
        assert_eq!(
            output_path(Path::new("noext"), Format::Png).unwrap(),
            Path::new("noext.png")
        );
        assert!(output_path(Path::new("shot.png"), Format::Png).is_err());
        assert!(output_path(Path::new(".."), Format::Png).is_err());
    }

    #[test]
    fn converts_files_beside_their_sources_and_reports_failures() {
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("my-screen.ans");
        std::fs::write(&input, b"\x1b[31mA\xdb").unwrap();
        for format in [Format::Png, Format::Jpeg, Format::WebP] {
            let output =
                convert(&input, format, Encoding::Cp437, FontDefinitions::default()).unwrap();
            assert_eq!(
                output,
                directory
                    .path()
                    .join(format!("my-screen.{}", format.extension()))
            );
            let decoded = image::open(&output).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (80 * 9, 16));
        }
        let missing = directory.path().join("missing.ans");
        assert_eq!(
            run(
                parse([OsString::from("--png"), input.into(), missing.into()]),
                FontDefinitions::default()
            ),
            1
        );
        assert!(!directory.path().join("missing.png").exists());
        assert_eq!(
            run(parse(args(&["--bogus"])), FontDefinitions::default()),
            2
        );
    }
}
