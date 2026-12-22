//! A job's description: the program, by the name the workers know it under,
//! its arguments and environment. Text, one item a line:
//!
//! ```text
//! run python
//! arg -m
//! arg sentinel_analysis.something
//! env OMP_NUM_THREADS=1
//! ```
//!
//! In a value, `\n` stands for a line end and `\\` for a backslash. The job
//! runs in an empty folder of its own. Its result is the file `result` in
//! that folder if it wrote one, else what it printed; an exit code other
//! than 0 is a failure. A long job keeps its state in the folder
//! `checkpoint` and goes on from what it finds there.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Spec {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

fn unescape(s: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some('\\') => '\\',
                _ => return Err(format!("bad escape in {s:?}")),
            },
            c => c,
        });
    }
    Ok(out)
}

impl Spec {
    pub fn encode(&self) -> String {
        let mut s = format!("run {}\n", escape(&self.program));
        for a in &self.args {
            s += &format!("arg {}\n", escape(a));
        }
        for (k, v) in &self.env {
            s += &format!("env {}={}\n", escape(k), escape(v));
        }
        s
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
        let mut spec = Spec::default();
        for line in text.lines() {
            let (key, value) = line
                .split_once(' ')
                .ok_or_else(|| format!("line without a value: {line:?}"))?;
            let value = unescape(value)?;
            match key {
                "run" if spec.program.is_empty() => spec.program = value,
                "arg" => spec.args.push(value),
                "env" => {
                    let (k, v) = value
                        .split_once('=')
                        .ok_or_else(|| format!("env without =: {line:?}"))?;
                    spec.env.push((k.to_string(), v.to_string()));
                }
                _ => return Err(format!("unexpected line: {line:?}")),
            }
        }
        if spec.program.is_empty() {
            return Err("no program".into());
        }
        Ok(spec)
    }
}
