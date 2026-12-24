use std::{
    collections::HashMap,
    fmt::Write,
    sync::{Arc, Mutex},
};

use color_eyre::{eyre::bail, Result};
use tera::{Tera, Value};
use vfs::VfsPath;

#[derive(Debug, PartialEq, Clone)]
pub struct Macro {
    label: String,
    arguments: Vec<String>,
    definition: String,
}

impl Macro {
    fn to_tera_macro(&self, mut out: impl Write) -> Result<()> {
        out.write_str("{% macro ")?;
        out.write_str(&self.label)?;
        out.write_str("(")?;
        for arg in self.arguments.iter().flat_map(|a| [", ", a]).skip(1) {
            out.write_str(arg)?;
        }
        out.write_str(") %}")?;
        // inside the shared definitions file, other macros are reached through `self::`
        out.write_str(&self.definition.replace("macros::", "self::"))?;
        out.write_str("{% endmacro ")?;
        out.write_str(&self.label)?;
        out.write_str(" %}")?;

        Ok(())
    }
}

#[derive(Default)]
pub struct Macros {
    macros: HashMap<String, Macro>,
    tera: Tera,
    loaded_files: LoadedFiles,
}

/// Paths given to `load_json`, relative to the site root
type LoadedFiles = Arc<Mutex<Vec<String>>>;

impl Macros {
    /// Reads `#+begin_macro name args...` blocks from the org source. The source is scanned
    /// directly, so org markup like `=verbatim=` doesn't mangle the definitions.
    /// `root` is the folder paths given to `load_json` are relative to.
    pub fn parse(source: &str, root: VfsPath) -> Result<Self> {
        let mut macros = HashMap::default();
        let mut in_macro: Option<(Macro, Vec<&str>)> = None;

        for line in source.lines() {
            let directive = line.trim_start().to_ascii_lowercase();
            if let Some((r#macro, lines)) = &mut in_macro {
                if directive.trim_end() == "#+end_macro" {
                    r#macro.definition = lines.join("\n");
                    let (r#macro, _) = in_macro.take().unwrap();
                    macros.insert(r#macro.label.clone(), r#macro);
                } else {
                    lines.push(line);
                }
            } else if directive.starts_with("#+begin_macro ") {
                let mut parameters = line.trim_start()["#+begin_macro ".len()..].split_whitespace();
                if let Some(label) = parameters.next() {
                    in_macro = Some((
                        Macro {
                            label: label.to_string(),
                            arguments: parameters.map(ToString::to_string).collect(),
                            definition: String::new(),
                        },
                        vec![],
                    ));
                }
            }
        }

        if let Some((r#macro, _)) = in_macro {
            bail!("macro {} is missing its #+end_macro", r#macro.label);
        }

        Self::from_macros(macros, root)
    }

    pub fn from_macros(macros: HashMap<String, Macro>, root: VfsPath) -> Result<Self> {
        let mut tera = Tera::default();
        let loaded_files = LoadedFiles::default();
        tera.register_function("load_json", make_load_json(root, loaded_files.clone()));

        // there's no register_macro function, so we need to make a template that contains all the macro definitions
        // we can then import this template in all the actual templates
        let mut macros_template = String::new();
        for m in macros.values() {
            m.to_tera_macro(&mut macros_template)?;
        }
        tera.add_raw_template("__all_macro_definitions", &macros_template)?;

        for m in macros.values() {
            let mut template = r#"{% import "__all_macro_definitions" as macros %}"#.to_string();
            template.push_str(&m.definition);

            tera.add_raw_template(&m.label, &template)?;
        }

        tera.build_inheritance_chains()?;

        Ok(Self {
            macros,
            tera,
            loaded_files,
        })
    }

    /// Every path `load_json` was called with so far, including ones that failed to load
    pub fn loaded_files(&self) -> Vec<String> {
        self.loaded_files.lock().unwrap().clone()
    }

    pub fn get<'a>(&'a self, name: &'_ str) -> Option<MacroProcessor<'a>> {
        self.macros.get(name).map(|definition| MacroProcessor {
            definition,
            tera: &self.tera,
        })
    }
}

/// `load_json(path="static/data.json")` reads and parses a json file relative to the site root
fn make_load_json(root: VfsPath, loaded_files: LoadedFiles) -> impl tera::Function {
    move |args: &HashMap<String, Value>| -> tera::Result<Value> {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .ok_or("load_json needs a `path` argument")?;
        loaded_files.lock().unwrap().push(path.to_string());
        let contents = root
            .join(path)
            .and_then(|p| p.read_to_string())
            .map_err(|e| format!("load_json couldn't read {path}: {e}"))?;
        serde_json::from_str(&contents)
            .map_err(|e| format!("load_json couldn't parse {path}: {e}").into())
    }
}

pub struct MacroProcessor<'a> {
    definition: &'a Macro,
    tera: &'a Tera,
}

impl<'a> MacroProcessor<'a> {
    pub fn process(&self, arguments: &str) -> Result<String> {
        let arguments = arguments
            .split(',')
            .map(|arg| arg.trim())
            .collect::<Vec<_>>();

        if arguments.len() != self.definition.arguments.len() {
            bail!(
                "macro call argument count mismatch for {}",
                self.definition.label
            );
        }

        let mut context = tera::Context::new();
        for (name, value) in self.definition.arguments.iter().zip(arguments.iter()) {
            context.insert(name, value);
        }

        let content = self.tera.render(&self.definition.label, &context)?;

        Ok(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vfs::MemoryFS;

    fn root() -> VfsPath {
        MemoryFS::new().into()
    }

    #[test]
    fn can_parse_macro_definition() {
        let source = "#+BEGIN_MACRO test name surname
hello {{ name }} {{ surname }}
#+END_MACRO";

        let macros = Macros::parse(source, root()).unwrap();

        assert_eq!(
            macros.macros.get("test").cloned(),
            Some(Macro {
                label: "test".to_string(),
                arguments: vec!["name".to_string(), "surname".to_string()],
                definition: "hello {{ name }} {{ surname }}".to_string()
            })
        );
    }

    #[test]
    fn can_parse_multiline_macro() {
        let source = "#+BEGIN_MACRO test name surname
hello {{ name }} {{ surname }}
this is a second line
#+END_MACRO";

        let macros = Macros::parse(source, root()).unwrap();

        assert_eq!(
            macros.macros.get("test").cloned(),
            Some(Macro {
                label: "test".to_string(),
                arguments: vec!["name".to_string(), "surname".to_string()],
                definition: "hello {{ name }} {{ surname }}\nthis is a second line".to_string()
            })
        );
    }

    #[test]
    fn org_markup_in_macro_is_kept() {
        let source = "* macros
#+begin_macro test kind
{% if kind == \"a\" %}=a= /b/ *c*{% elif kind == \"b\" %}b{% endif %}
#+end_macro";

        let macros = Macros::parse(source, root()).unwrap();

        assert_eq!(
            "=a= /b/ *c*",
            macros.get("test").unwrap().process("a").unwrap()
        );
    }

    #[test]
    fn to_tera_macro() {
        let m = Macro {
            label: "test".to_string(),
            arguments: vec!["arg1".to_string(), "arg2".to_string()],
            definition: "hello {{ arg1 }} hey {{ arg2 }}".to_string(),
        };

        const RES: &str =
            "{% macro test(arg1, arg2) %}hello {{ arg1 }} hey {{ arg2 }}{% endmacro test %}";

        let mut out = String::new();
        m.to_tera_macro(&mut out).unwrap();
        assert_eq!(RES, out);
    }

    #[test]
    fn can_call_macro() {
        let m = Macro {
            label: "test".to_string(),
            arguments: vec!["arg1".to_string(), "arg2".to_string()],
            definition: "hello {{ arg1 }} hey {{ arg2 }}".to_string(),
        };

        let macros =
            Macros::from_macros([("test".to_string(), m)].into_iter().collect(), root()).unwrap();

        assert_eq!(
            "hello name1 hey name2",
            macros.get("test").unwrap().process("name1, name2").unwrap()
        );
    }

    #[test]
    fn can_call_macro_argument_count_mismatch() {
        let m = Macro {
            label: "test".to_string(),
            arguments: vec!["arg1".to_string(), "arg2".to_string()],
            definition: "hello {{ arg1 }} hey {{ arg2 }}".to_string(),
        };

        let macros =
            Macros::from_macros([("test".to_string(), m)].into_iter().collect(), root()).unwrap();

        assert!(macros
            .get("test")
            .unwrap()
            .process("name1, name2, name3")
            .is_err());
    }

    #[test]
    fn can_call_macro_from_inside_macro() {
        let macro1 = Macro {
            label: "macro1".to_string(),
            arguments: vec!["arg1".to_string()],
            definition: "hello {{ macros::macro2(name=arg1) }}".to_string(),
        };
        let macro2 = Macro {
            label: "macro2".to_string(),
            arguments: vec!["name".to_string()],
            definition: "my name is {{ name }}".to_string(),
        };

        let macros = Macros::from_macros(
            [
                ("macro1".to_string(), macro1),
                ("macro2".to_string(), macro2),
            ]
            .into_iter()
            .collect(),
            root(),
        )
        .unwrap();

        assert_eq!(
            "hello my name is annie",
            macros.get("macro1").unwrap().process("annie").unwrap()
        );
    }

    #[test]
    fn nested_macro_calls() {
        let outer = Macro {
            label: "outer".to_string(),
            arguments: vec!["name".to_string()],
            definition: "[{{ macros::middle(name=name) }}]".to_string(),
        };
        let middle = Macro {
            label: "middle".to_string(),
            arguments: vec!["name".to_string()],
            definition: "({{ macros::inner(name=name) }})".to_string(),
        };
        let inner = Macro {
            label: "inner".to_string(),
            arguments: vec!["name".to_string()],
            definition: "{{ name }}".to_string(),
        };

        let macros = Macros::from_macros(
            [outer, middle, inner]
                .into_iter()
                .map(|m| (m.label.clone(), m))
                .collect(),
            root(),
        )
        .unwrap();

        assert_eq!(
            "[(annie)]",
            macros.get("outer").unwrap().process("annie").unwrap()
        );
    }

    #[test]
    fn load_json() {
        let root = root();
        root.join("data").unwrap().create_dir().unwrap();
        root.join("data/annie.json")
            .unwrap()
            .create_file()
            .unwrap()
            .write_all(br#"{"name": "annie", "pets": ["cat"]}"#)
            .unwrap();

        let m = Macro {
            label: "person".to_string(),
            arguments: vec!["id".to_string()],
            definition: r#"{% set p = load_json(path="data/" ~ id ~ ".json") %}{{ p.name }} has a {{ p.pets.0 }}"#
                .to_string(),
        };
        let macros =
            Macros::from_macros([("person".to_string(), m)].into_iter().collect(), root).unwrap();

        assert_eq!(
            "annie has a cat",
            macros.get("person").unwrap().process("annie").unwrap()
        );
        assert!(macros.get("person").unwrap().process("nobody").is_err());
        assert_eq!(
            vec!["data/annie.json", "data/nobody.json"],
            macros.loaded_files()
        );
    }
}
