mod app;
mod boxdraw;
mod config;
mod copy;
mod font;
mod keys;
mod layout;
mod pty;
mod render;
mod sixel;
mod term;
mod wl;

const HELP: &str = "tabi - tiling Wayland terminal

usage: tabi [options] [-e command [args...]]

  -c, --config FILE             use FILE instead of ~/.config/tabi/tabi.ini
  -d, --working-directory DIR   start in DIR
  -e, --command CMD [ARGS...]   run CMD instead of the shell
  -h, --help                    show this help
  -V, --version                 show the version";

fn main() {
    let (mut path, mut dir, mut cmd) = (config::default_path(), None, Vec::new());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = || {
            args.next().unwrap_or_else(|| {
                eprintln!("tabi: {a} needs a value");
                std::process::exit(2)
            })
        };
        match a.as_str() {
            "-c" | "--config" => path = value().into(),
            "-d" | "--working-directory" => dir = Some(value()),
            "-e" | "--command" => {
                cmd.push(value());
                cmd.extend(args.by_ref());
            }
            "-h" | "--help" => return println!("{HELP}"),
            "-V" | "--version" => return println!("tabi {}", env!("CARGO_PKG_VERSION")),
            _ => {
                eprintln!("tabi: unknown option {a}\n\n{HELP}");
                std::process::exit(2);
            }
        }
    }
    if let Err(e) = wl::run(path, dir, cmd) {
        eprintln!("tabi: {e}");
        std::process::exit(1);
    }
}
