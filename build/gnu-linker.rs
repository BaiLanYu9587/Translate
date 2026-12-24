// rustc can recover physical paths from crate metadata even when Cargo builds
// through SUBST. Give GNU tools the ASCII alias again before running GCC.
use std::{borrow::Cow, env, ffi::OsString, fs, io, path::PathBuf, process::Command};

fn map_paths<'a>(arg: &'a str, roots: &[String], alias: &str) -> Cow<'a, str> {
    let mut result = Cow::Borrowed(arg);
    for root in roots {
        if result.contains(root) {
            result = Cow::Owned(result.replace(root, alias));
        }
    }
    result
}

fn response_escape(path: &str) -> String {
    // rustc uses POSIX escapes (including for backslashes) for GNU @files.
    path.replace('\\', r"\\").replace(' ', r"\ ")
}

fn main() -> io::Result<()> {
    let root = env::var("SPACE_TRANSLATE_BUILD_ROOT").expect("missing build cache root");
    let alias = env::var("SPACE_TRANSLATE_BUILD_ALIAS").expect("missing build cache alias");
    let roots = [format!(r"\\?\{root}"), root.clone(), root.replace('\\', "/")];
    let response_roots = roots.each_ref().map(|root| response_escape(root));
    let gcc = env::var_os("SPACE_TRANSLATE_BUILD_GCC").expect("missing GNU linker");
    let mut command = Command::new(gcc);
    let mut temporary = Vec::new();
    let result = (|| {
        for arg in env::args_os().skip(1) {
            let Ok(arg) = arg.into_string() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid linker argument",
                ));
            };
            if let Some(response) = arg.strip_prefix('@') {
                let response = PathBuf::from(map_paths(response, &roots, &alias).as_ref());
                let contents = fs::read_to_string(&response)?;
                if let Cow::Owned(mapped) = map_paths(&contents, &response_roots, &alias) {
                    let copy = response.with_extension(format!("{}.rsp", std::process::id()));
                    let mut name = OsString::from("@");
                    name.push(&copy);
                    temporary.push(copy);
                    fs::write(temporary.last().unwrap(), mapped)?;
                    command.arg(name);
                    continue;
                }
            }
            command.arg(map_paths(&arg, &roots, &alias).as_ref());
        }
        command.status()
    })();
    for file in temporary {
        fs::remove_file(file)?;
    }
    std::process::exit(result?.code().unwrap_or(1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_direct_and_escaped_arguments() {
        let root = r"D:\示例\space project\.cargo-target";
        let roots = [format!(r"\\?\{root}"), root.to_owned(), root.replace('\\', "/")];
        for path in &roots {
            let arg = format!(r"-L{path}\release\file.rlib");
            let expected = r"-LZ:\release\file.rlib";
            assert_eq!(map_paths(&arg, &roots, "Z:"), expected);
            let escaped_roots = roots.each_ref().map(|root| response_escape(root));
            let response = format!("{}\n-lkernel32\n", response_escape(&arg));
            let expected = format!("{}\n-lkernel32\n", response_escape(expected));
            assert_eq!(map_paths(&response, &escaped_roots, "Z:"), expected);
        }
        assert_eq!(map_paths("-lkernel32", &roots, "Z:"), "-lkernel32");
    }
}
