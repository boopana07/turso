//! Compares the type of the result column of generated `SELECT <expression>`
//! statements in tursopg with the type in PostgreSQL. Runs when PG_DSN names
//! a PostgreSQL server. With COMPARE_VALUES=1, a second test also runs the
//! statements on one row and compares the values and the SQLSTATEs.

mod generator;
mod live_pg;
mod run;

use generator::Generator;
use live_pg::LivePg;
use run::{skip_where_the_parser_differs, Answer, Expected, Run};
use turso_pg::{Connection, DatabaseOpts, OpenFlags};

#[test]
fn result_column_types_agree_with_postgres() {
    let Some(pg) = LivePg::connect_from_env() else {
        eprintln!("PG_DSN is not set; skipping");
        return;
    };
    pg.query("SET statement_timeout = '2s'")
        .expect("the timeout is set");
    let mut run = Run::from_env("type_differential");
    let mut generator = Generator::new(run.seed, run.wrong_args, true);
    let (_io, db) =
        turso_pg::open_database(":memory:", None, OpenFlags::default(), DatabaseOpts::new())
            .expect("the database opens");
    let tursopg = Connection::connect(&db).expect("the connection opens");
    // Both databases get the same table, so it has only the column types that
    // tursopg can create.
    let dropped = generator.retain_columns(|sql_type| {
        let created = tursopg.execute(format!("CREATE TABLE probe (x {sql_type})"));
        if created.is_ok() {
            tursopg
                .execute("DROP TABLE probe")
                .expect("the probe table is dropped");
        }
        created.is_ok()
    });
    println!("column types that tursopg can't create: {dropped:?}");
    pg.query(&generator.create_table_sql(true))
        .expect("the table is created");
    (generator.row_type, generator.row_array_type) = live_pg::row_types_of_table(&pg);
    tursopg
        .execute(generator.create_table_sql(false))
        .expect("tursopg creates the table");
    for _ in 0..run.cases {
        generator.wrong_args = run.wrong_args && generator.r.one_in(3);
        let case = generator.begin_case(true);
        let expression = generator.expression();
        let select = format!("SELECT {expression} AS c{} LIMIT 1", case.from);
        let expected = skip_where_the_parser_differs(&select, ask_postgres(&pg, &select));
        run.compare(&expression, expected, ask_tursopg(&tursopg, &pg, &select));
    }
    run.finish();
}

/// The type of the result column of `select` in PostgreSQL, as its oid and
/// name. The statement is prepared, not run, so the type is the one that a
/// client sees.
fn ask_postgres(pg: &LivePg, select: &str) -> Expected {
    if let Err(error) = pg.query(&format!("PREPARE type_columns AS {select}")) {
        return Expected::Error(error);
    }
    let rows = pg
        .query(
            "SELECT result_types[1]::oid, format_type(result_types[1]::oid, NULL) \
             FROM pg_prepared_statements WHERE name = 'type_columns'",
        )
        .expect("the statement is prepared");
    pg.query("DEALLOCATE type_columns")
        .expect("the statement is prepared");
    let field = |index: usize| rows[0][index].clone().unwrap_or_default();
    Expected::Value(format!("{} {}", field(0), field(1)))
}

/// The type of the result column of `select` in tursopg, as its oid and the
/// name that PostgreSQL gives that oid. A column without a dialect type has
/// no PostgreSQL type, whatever its type name is.
fn ask_tursopg(tursopg: &Connection, pg: &LivePg, select: &str) -> Answer {
    let statement = match tursopg.prepare(select) {
        Ok(statement) => statement,
        Err(error) => return answer_of_error(&error),
    };
    let info = match statement.get_column_type_info(0) {
        Ok(info) => info,
        Err(error) => return Answer::Error(error.to_string()),
    };
    let Some(ty) = info.as_ref().and_then(|info| info.dialect_type) else {
        let name = info.map_or_else(|| "none".to_string(), |info| info.declared_name);
        return Answer::NoType(name);
    };
    let oid = i64::from(ty.id.0);
    let name = pg
        .format_type(oid)
        .expect("PostgreSQL names every pg_type oid");
    Answer::Type(format!("{oid} {name}"))
}

/// The answer for a statement that fails with `error`: a refusal
/// (feature_not_supported), with its message, or another error.
fn answer_of_error(error: &turso_pg::Error) -> Answer {
    if error.sqlstate == SQLSTATE_FEATURE_NOT_SUPPORTED {
        Answer::Refused(error.message.clone())
    } else {
        Answer::Error(error.to_string())
    }
}

const SQLSTATE_FEATURE_NOT_SUPPORTED: &str = "0A000";

/// Runs generated `SELECT <expression>` statements on a table with one row
/// in tursopg and in PostgreSQL, and compares the text of the value or the
/// SQLSTATE of the error. Runs when PG_DSN names a PostgreSQL server and
/// COMPARE_VALUES=1. It writes each difference as a JSON line to the file
/// that DIFF_OUT names. It does not fail: it reports counts per class.
#[test]
fn result_values_agree_with_postgres() {
    if std::env::var("COMPARE_VALUES").as_deref() != Ok("1") {
        eprintln!("COMPARE_VALUES is not 1; skipping");
        return;
    }
    let Some(pg) = LivePg::connect_from_env() else {
        eprintln!("PG_DSN is not set; skipping");
        return;
    };
    pg.query("SET statement_timeout = '2s'")
        .expect("the timeout is set");
    let out_path = std::env::var("DIFF_OUT").ok();
    let mut out = out_path
        .as_ref()
        .map(|path| std::fs::File::create(path).expect("DIFF_OUT can be created"));
    // A statement that tursopg runs for longer than HANG_SECS is a hang. A
    // statement timeout does not stop a long call of one function, so a
    // watchdog writes the statement and ends the process. A rerun with the
    // statement in the file that SKIP_SQL names goes on past it.
    let skip: std::collections::HashSet<String> = std::env::var("SKIP_SQL")
        .map(|path| {
            std::fs::read_to_string(path)
                .expect("SKIP_SQL can be read")
                .lines()
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let current: std::sync::Arc<std::sync::Mutex<Option<(std::time::Instant, String)>>> =
        Default::default();
    let hang_secs: u64 = std::env::var("HANG_SECS").map_or(20, |n| n.parse().expect("a number"));
    {
        let current = current.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let guard = current.lock().unwrap();
            let Some((start, sql)) = guard.as_ref() else {
                continue;
            };
            if start.elapsed().as_secs() < hang_secs {
                continue;
            }
            let line = serde_json::json!({ "class": "E hang", "sql": sql });
            println!("hang: {sql}");
            if let Some(path) = &out_path {
                use std::io::Write;
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(path)
                    .expect("DIFF_OUT can be opened");
                writeln!(file, "{line}").expect("the hang is written");
            }
            std::process::exit(3);
        });
    }
    let run = Run::from_env("type_differential");
    let mut generator = Generator::new(run.seed, run.wrong_args, true);
    let (mut tursopg, insert) = TursoSide::open(&mut generator);
    println!("row: {insert}");
    pg.query(&generator.create_table_sql(true))
        .expect("the table is created");
    pg.query(&insert).expect("the row is inserted");
    (generator.row_type, generator.row_array_type) = live_pg::row_types_of_table(&pg);
    let mut counts: std::collections::BTreeMap<&'static str, usize> = Default::default();
    for _ in 0..run.cases {
        generator.wrong_args = run.wrong_args && generator.r.one_in(3);
        let case = generator.begin_case(true);
        let expression = generator.expression();
        let select = format!("SELECT {expression} AS c{} LIMIT 1", case.from);
        let expected = match pg.query(&select) {
            Ok(rows) => Expected::Value(first_value(
                rows.into_iter()
                    .next()
                    .map(|row| row.into_iter().next().flatten()),
            )),
            Err(error) => Expected::Error(error),
        };
        let expected = skip_where_the_parser_differs(&select, expected);
        if skip.contains(&select) {
            *counts.entry("E hang (skipped)").or_insert(0) += 1;
            continue;
        }
        *current.lock().unwrap() = Some((std::time::Instant::now(), select.clone()));
        let actual = tursopg.run(&select);
        *current.lock().unwrap() = None;
        let class = match (&expected, &actual) {
            (Expected::Skip(_), _) => "skipped",
            (Expected::Error(e), _) if e.sqlstate == "57014" => "skipped",
            (_, ValueAnswer::Panic(_)) => "E panic",
            (Expected::Value(a), ValueAnswer::Value(b)) if a == b => "same value",
            (Expected::Value(_), ValueAnswer::Value(_)) => "A different value",
            (Expected::Error(_), ValueAnswer::Value(_)) => "B only PostgreSQL fails",
            (Expected::Error(a), ValueAnswer::Error(b, _)) if a.sqlstate == *b => {
                "both fail, same SQLSTATE"
            }
            (Expected::Error(_), ValueAnswer::Error(_, _)) => "C different SQLSTATE",
            (Expected::Value(_), ValueAnswer::Error(state, _))
                if *state == SQLSTATE_FEATURE_NOT_SUPPORTED =>
            {
                "D refused (0A000)"
            }
            (Expected::Value(_), ValueAnswer::Error(_, _)) => "C only tursopg fails",
        };
        *counts.entry(class).or_insert(0) += 1;
        if matches!(class, "skipped" | "same value" | "both fail, same SQLSTATE") {
            continue;
        }
        let postgres = match &expected {
            Expected::Value(value) => serde_json::json!({ "value": value }),
            Expected::Error(error) => {
                serde_json::json!({ "sqlstate": error.sqlstate, "message": error.message })
            }
            Expected::Skip(_) => unreachable!("a skipped case is not written"),
        };
        let tursopg_answer = match &actual {
            ValueAnswer::Value(value) => serde_json::json!({ "value": value }),
            ValueAnswer::Error(state, message) => {
                serde_json::json!({ "sqlstate": state, "message": message })
            }
            ValueAnswer::Panic(message) => serde_json::json!({ "panic": message }),
        };
        if let Some(out) = out.as_mut() {
            use std::io::Write;
            let line = serde_json::json!({
                "class": class, "sql": select, "postgres": postgres, "tursopg": tursopg_answer,
            });
            writeln!(out, "{line}").expect("the difference is written");
            out.flush().expect("the difference is written");
        }
        if matches!(actual, ValueAnswer::Panic(_)) {
            tursopg = TursoSide::open(&mut generator).0;
        }
    }
    println!("value classes: {counts:#?}");
}

/// The text of a value as the test compares it. NULL has its own text.
fn first_value(value: Option<Option<String>>) -> String {
    match value {
        None => "<no row>".to_string(),
        Some(None) => "<null>".to_string(),
        Some(Some(text)) => text,
    }
}

enum ValueAnswer {
    Value(String),
    Error(String, String),
    Panic(String),
}

/// A tursopg database with the table `ty` and its one row.
struct TursoSide {
    _io: std::sync::Arc<dyn turso_core::IO>,
    _db: std::sync::Arc<turso_core::Database>,
    connection: std::sync::Arc<Connection>,
}

impl TursoSide {
    /// Opens the database and returns it with the INSERT of its row.
    fn open(generator: &mut Generator) -> (TursoSide, String) {
        let (io, db) =
            turso_pg::open_database(":memory:", None, OpenFlags::default(), DatabaseOpts::new())
                .expect("the database opens");
        let connection = Connection::connect(&db).expect("the connection opens");
        generator.retain_columns(|sql_type| {
            let created = connection.execute(format!("CREATE TABLE probe (x {sql_type})"));
            if created.is_ok() {
                connection
                    .execute("DROP TABLE probe")
                    .expect("the probe table is dropped");
            }
            created.is_ok()
        });
        connection
            .execute(generator.create_table_sql(false))
            .expect("tursopg creates the table");
        let insert = generator.insert_row_sql(|value| {
            connection
                .prepare(format!("SELECT {value}"))
                .and_then(|mut statement| statement.run_collect_rows())
                .is_ok()
        });
        connection
            .execute(&insert)
            .expect("tursopg inserts the row");
        let side = TursoSide {
            _io: io,
            _db: db,
            connection: std::sync::Arc::new(connection),
        };
        (side, insert)
    }

    fn run(&self, select: &str) -> ValueAnswer {
        let connection = self.connection.clone();
        let select = select.to_string();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let error =
                |e: turso_pg::Error| ValueAnswer::Error(e.sqlstate.to_string(), e.to_string());
            let mut statement = match connection.prepare(&select) {
                Ok(statement) => statement,
                Err(e) => return error(e),
            };
            statement.set_query_timeout_override(Some(Some(std::time::Duration::from_secs(5))));
            let text_type = turso_pg::TextType::of_column(&statement, 0);
            let rows = match statement.run_collect_rows() {
                Ok(rows) => rows,
                Err(e) => return error(e),
            };
            let Some(row) = rows.into_iter().next() else {
                return ValueAnswer::Value("<no row>".to_string());
            };
            match turso_pg::value_text(&row[0], &text_type, statement.connection()) {
                Ok(text) => ValueAnswer::Value(first_value(Some(text))),
                Err(e) => ValueAnswer::Error(
                    turso_pg::ErrorReport::from(&e).sqlstate.to_string(),
                    e.to_string(),
                ),
            }
        }));
        result.unwrap_or_else(|payload| {
            let message = payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default();
            ValueAnswer::Panic(message)
        })
    }
}
