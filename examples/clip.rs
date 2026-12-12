//! A small command-line clipboard tool.
//!
//! ```text
//! cargo run --example clip -- [--primary | --secondary] [--sensitive] <command>
//! ```
//!
//! On macOS, copy a GIF as a native format and save it without conversion:
//!
//! ```sh
//! cargo run --example clip -- set-raw com.compuserve.gif source.gif
//! cargo run --example clip -- get-image copy.gif
//! # Prints image/gif
//! ```

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::{env, fs, io};

use rclipboard::{Clipboard, Options, Selection};

const USAGE: &str = "usage: clip [--primary | --secondary] [--sensitive] <command>

commands:
  get-text                 print the text
  set-text <text>          copy text
  get-html                 print the HTML
  set-html <html> <text>   copy HTML with a plain-text alternative
  get-rtf <file>           save the RTF bytes to a file
  set-rtf <file> <text>    copy RTF with a plain-text alternative
  get-image <file>         save the image to a file and print its MIME type
  set-image <file>         copy a PNG file
  get-files                print the file paths
  set-files <path>...      copy file paths
  formats                  print the native format names
  get-raw <name>           write the bytes of one native format to stdout
  set-raw <name> <file>    copy a file as one native format
  clear                    clear the clipboard";

fn main() -> ExitCode {
    match run(env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("clip: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(mut args: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    let mut options = Options::new();
    while let Some(flag) = args.first().filter(|arg| arg.starts_with("--")) {
        options = match flag.as_str() {
            "--primary" => options.selection(Selection::Primary),
            "--secondary" => options.selection(Selection::Secondary),
            "--sensitive" => options.sensitive(true),
            _ => return Err(USAGE.into()),
        };
        args.remove(0);
    }
    let clipboard = Clipboard::with_options(options)?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["get-text"] => print_value(clipboard.get_text()?),
        ["set-text", text] => clipboard.set_text(text)?,
        ["get-html"] => print_value(clipboard.get_html()?),
        ["set-html", html, text] => clipboard.set_html(html, text)?,
        ["get-rtf", file] => match clipboard.get_rtf()? {
            Some(rtf) => fs::write(file, rtf)?,
            None => return Err("the clipboard has no RTF data".into()),
        },
        ["set-rtf", file, text] => clipboard.set_rtf(&fs::read(file)?, text)?,
        ["get-image", file] => match clipboard.get_image()? {
            Some(image) => {
                fs::write(file, image.data)?;
                println!("{}", image.mime);
            }
            None => return Err("the clipboard has no image".into()),
        },
        ["set-image", file] => clipboard.set_image(&fs::read(file)?)?,
        ["get-files"] => {
            for file in clipboard.get_files()?.unwrap_or_default() {
                println!("{}", file.display());
            }
        }
        ["set-files", files @ ..] => {
            let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
            clipboard.set_files(&files)?;
        }
        ["formats"] => {
            for format in clipboard.formats()? {
                println!("{format}");
            }
        }
        ["get-raw", name] => match clipboard.get_raw(name)? {
            Some(bytes) => io::stdout().write_all(&bytes)?,
            None => return Err(format!("the clipboard has no {name:?} data").into()),
        },
        ["set-raw", name, file] => clipboard.set_raw(&[(name, &fs::read(file)?)])?,
        ["clear"] => clipboard.clear()?,
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn print_value(value: Option<String>) {
    if let Some(value) = value {
        println!("{value}");
    }
}
