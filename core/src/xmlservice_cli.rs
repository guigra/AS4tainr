//! PASE's xmlservice-cli (/QOpenSys/pkgs/bin/xmlservice-cli, from the
//! XMLSERVICE project, BSD-3-Clause: utils/xmlservice-cli.c): XMLSERVICE
//! XML read from standard input, run, and the XML it gives back written
//! to standard output. Python's and Node's itoolkit run it for their SSH
//! transport, with no options.
//!
//! IBM i's program calls RUNASCII of the service program
//! QXMLSERV/XMLSTOREDP with the input in CCSID 1208. as4tainr runs the
//! same XMLSERVICE code through its SQL procedure QXMLSERV.iPLUGR15M
//! (XMLSERVICE's xmlstoredp.sql: IPC, CTL and the input as a CLOB, the
//! output as a result set), so the procedure must be in QXMLSERV, the
//! library IBM i's program names (XMLSERVICE built there with its
//! configure's --library=QXMLSERV, or the procedure made there). The
//! result set's rows are joined and cut at the first null character (the
//! program writes the output buffer up to its null).
//!
//! What PUB400 shows (tools/golden/xmlservice-cli.txt): `-h` writes
//! `usage: PATH [-h] [-v] [-c ctl] [-i ipc]` to standard output, exit
//! status 0; `-v` writes `xmlservice-cli 1.1.0`; an option it does not
//! know writes getopt's diagnostic (`PATH: illegal option -- x`) and the
//! usage to standard error, exit status 1; XML in gives XMLSERVICE's
//! output and a new line, exit status 0. With no -c or -i both are empty,
//! as the program's source has it.

use crate::commands::Job;

/// The program's version (utils/xmlservice-cli.c, VERSION).
const VERSION: &str = "1.1.0";

/// The SQL procedure the XML goes through.
const PROCEDURE: &str = "QXMLSERV.IPLUGR15M";

/// What the program wrote and its exit status.
pub struct Output {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: u8,
}

impl Output {
    fn out(text: String) -> Output {
        Output {
            stdout: text.into_bytes(),
            stderr: Vec::new(),
            status: 0,
        }
    }

    fn err(text: String, status: u8) -> Output {
        Output {
            stdout: Vec::new(),
            stderr: text.into_bytes(),
            status,
        }
    }
}

/// The options, as getopt("hvc:i:") reads them.
#[derive(Debug, PartialEq)]
enum Parsed {
    Run {
        ctl: String,
        ipc: String,
    },
    /// The usage, on standard error after getopt's diagnostic when there
    /// is one.
    Usage {
        diag: Option<String>,
    },
    Version,
}

fn parse(args: &[String]) -> Parsed {
    let mut ctl = String::new();
    let mut ipc = String::new();
    let mut words = args.iter();
    while let Some(a) = words.next() {
        if a == "--" {
            break;
        }
        // getopt stops at the first operand; the program reads none.
        let Some(c) = a.strip_prefix('-').and_then(|f| f.chars().next()) else {
            break;
        };
        match c {
            'h' => return Parsed::Usage { diag: None },
            'v' => return Parsed::Version,
            'c' | 'i' => {
                // The value: the rest of this word, else the next word.
                let rest = a.get(1 + c.len_utf8()..).unwrap_or("");
                let value = if !rest.is_empty() {
                    rest.to_string()
                } else if let Some(next) = words.next() {
                    next.clone()
                } else {
                    return Parsed::Usage {
                        diag: Some(format!("option requires an argument -- {c}")),
                    };
                };
                if c == 'c' {
                    ctl = value;
                } else {
                    ipc = value;
                }
            }
            _ => {
                return Parsed::Usage {
                    diag: Some(format!("illegal option -- {c}")),
                }
            }
        }
    }
    Parsed::Run { ctl, ipc }
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// The options (`args`), read before anything else as the program reads
/// them: Ok with -c's and -i's values, or Err with what -h, -v or an
/// option it does not know writes. `argv0` is the name it was started by
/// (shown in its usage).
pub fn options(argv0: &str, args: &[String]) -> Result<(String, String), Output> {
    match parse(args) {
        Parsed::Usage { diag } => {
            let text = format!("usage: {argv0} [-h] [-v] [-c ctl] [-i ipc]\n");
            Err(match diag {
                None => Output::out(text),
                Some(d) => Output::err(format!("{argv0}: {d}\n{text}"), 1),
            })
        }
        Parsed::Version => Err(Output::out(format!("xmlservice-cli {VERSION}\n"))),
        Parsed::Run { ctl, ipc } => Ok((ctl, ipc)),
    }
}

/// Run the XML of standard input (`input`) with the options' -c and -i.
pub async fn run(job: &Job<'_>, argv0: &str, ctl: &str, ipc: &str, input: &[u8]) -> Output {
    // The input is UTF-8 (CCSID 1208, as the program passes it), up to a
    // null character (an SQL string cannot hold one).
    let xml = String::from_utf8_lossy(input);
    let xml = xml.split('\0').next().unwrap_or("");
    match call(job, ipc, ctl, xml).await {
        Ok(out) => {
            let mut stdout = out.into_bytes();
            stdout.push(b'\n');
            Output {
                stdout,
                stderr: Vec::new(),
                status: 0,
            }
        }
        Err(e) => Output::err(format!("{argv0}: XMLSTOREDP error: {e:#}\n"), 1),
    }
}

/// XMLSERVICE's output for the XML: the procedure's result set joined.
async fn call(job: &Job<'_>, ipc: &str, ctl: &str, xml: &str) -> anyhow::Result<String> {
    let libl = job.library_list();
    let url = job.env.database_url.clone();
    let mut session = crate::sql::Session::open(job.client, &url, &libl).await?;
    session
        .set_context(&job.user, job.curlib.clone(), None)
        .await?;
    let env = crate::sqlpl::Env {
        session: &session,
        catalog: job.client,
        database_url: &url,
        libl: &libl,
        user: &job.user,
        curlib: job.curlib.clone(),
    };
    let args = vec![quote(ipc), quote(ctl), quote(xml)];
    let (_, out) = crate::sqlpl::call_exprs(&env, PROCEDURE, &args).await?;
    let rows = out
        .result_sets
        .into_iter()
        .next()
        .map(|(_, rows)| rows)
        .unwrap_or_default();
    let mut joined = String::new();
    for r in rows {
        if let Some(Some(v)) = r.into_iter().next() {
            joined.push_str(&v);
        }
    }
    Ok(joined.split('\0').next().unwrap_or("").to_string())
}
