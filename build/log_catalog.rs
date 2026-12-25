//! 仅提取项目日志宏的静态格式串。编译期保留占位符，运行期无需格式化任何动态正文。
use proc_macro2::{TokenStream, TokenTree};
use std::{collections::BTreeMap, env, fs, path::Path};

type Catalog = BTreeMap<(String, usize), String>;

fn collect(stream: TokenStream, file: &str, sites: &mut Catalog) {
    let mut name = None;
    let mut bang = false;
    for token in stream {
        match token {
            TokenTree::Ident(ident) => {
                name = matches!(
                    ident.to_string().as_str(),
                    "info" | "debug" | "warn" | "error" | "trace"
                )
                .then(|| ident.span().start().line);
                bang = false;
            }
            TokenTree::Punct(p) if p.as_char() == '!' => bang = true,
            TokenTree::Group(group) => {
                if let Some(line) = name.take().filter(|_| bang) {
                    // 字段赋值右侧的字符串不是消息。仅接收开头或逗号之后的独立字符串。
                    let mut start = true;
                    for arg in group.stream() {
                        if start
                            && matches!(&arg, TokenTree::Literal(lit) if lit.to_string().starts_with('"'))
                        {
                            sites.insert((file.to_owned(), line), arg.to_string());
                            break;
                        }
                        start = matches!(arg, TokenTree::Punct(p) if p.as_char() == ',');
                    }
                } else {
                    collect(group.stream(), file, sites);
                }
                bang = false;
            }
            _ => {
                name = None;
                bang = false;
            }
        }
    }
}

fn visit(dir: &Path, sites: &mut Catalog) {
    for entry in fs::read_dir(dir).expect("读取源码目录失败") {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            visit(&path, sites);
        } else if kind.is_file() && path.extension().is_some_and(|e| e == "rs") {
            let source = fs::read_to_string(&path).unwrap();
            if source.contains("tracing") || source.contains("info!") || source.contains("warn!") {
                let file = path.to_string_lossy().replace('\\', "/");
                let tokens = source
                    .parse()
                    .unwrap_or_else(|_| panic!("无法解析日志调用点 {file}"));
                collect(tokens, &file, sites);
            }
        }
    }
}

pub(super) fn generate() {
    println!("cargo:rerun-if-changed=build/log_catalog.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let mut sites = Catalog::new();
    for dir in ["src", "interconnect-sdk/crates"] {
        println!("cargo:rerun-if-changed={dir}");
        visit(Path::new(dir), &mut sites);
    }
    let mut output = String::from("&[\n");
    for ((file, line), literal) in sites {
        output.push_str(&format!("({file:?}, {line}, {literal}),\n"));
    }
    output.push(']');
    fs::write(
        Path::new(&env::var_os("OUT_DIR").unwrap()).join("log_sites.rs"),
        output,
    )
    .unwrap();
}
