use inference_profiler::sqlite::Connection;
use inference_profiler::store::Store;
use std::path::Path;

#[test]
fn migration_creates_required_tables() {
    let store = Store::create(Path::new(":memory:")).unwrap();

    let rows = store
        .connection()
        .query("SELECT name FROM sqlite_master WHERE type = 'table'", &[])
        .unwrap();

    let names: Vec<String> = rows.iter().map(|row| row.text("name").unwrap()).collect();

    for required in [
        "configurations",
        "experiments",
        "cells",
        "requests",
        "retained_texts",
        "telemetry_samples",
        "cell_summaries",
    ] {
        assert!(names.iter().any(|name| name == required));
    }
}

#[test]
fn empty_experiment_registry() {
    let store = Store::create(Path::new(":memory:")).unwrap();
    assert!(store.list_experiments().unwrap().is_empty());
}

#[test]
fn sqlite_insert_and_read() {
    let db = Connection::open(Path::new(":memory:"), true).unwrap();

    db.execute_batch(
        "CREATE TABLE fixture (
            id INTEGER PRIMARY KEY,
            value TEXT NOT NULL
        ) STRICT;
        INSERT INTO fixture VALUES (1, 'inference');",
    )
    .unwrap();

    let rows = db.query("SELECT id, value FROM fixture", &[]).unwrap();

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].integer("id").unwrap(), 1);
    assert_eq!(rows[0].text("value").unwrap(), "inference");
}

#[test]
fn sqlite_constraint_enforcement() {
    let db = Connection::open(Path::new(":memory:"), true).unwrap();

    db.execute_batch(
        "CREATE TABLE fixture (
            value INTEGER CHECK(value >= 0)
        ) STRICT;",
    )
    .unwrap();

    assert!(db.execute("INSERT INTO fixture VALUES (-1)", &[],).is_err());
}

#[test]
fn sqlite_transaction_rollback() {
    let db = Connection::open(Path::new(":memory:"), true).unwrap();

    db.execute_batch("CREATE TABLE fixture (id INTEGER PRIMARY KEY) STRICT;")
        .unwrap();

    let result = db.transaction(|db| {
        db.execute("INSERT INTO fixture VALUES (1)", &[])?;
        db.execute("INSERT INTO fixture VALUES (1)", &[])?;
        Ok(())
    });

    assert!(result.is_err());

    let rows = db
        .query("SELECT COUNT(*) AS total FROM fixture", &[])
        .unwrap();

    assert_eq!(rows[0].integer("total").unwrap(), 0);
}
