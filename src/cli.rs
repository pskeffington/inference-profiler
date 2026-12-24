use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use crate::config::{cell_to_json, ExperimentConfig};
use crate::contracts::{EvidenceClass, PROFILER_VERSION};
use crate::error::ProfilerError;
use crate::http::Endpoint;
use crate::json::Json;
use crate::mock::{MockProfile, MockServer};
use crate::plan::build_plan;
use crate::report::build_report;
use crate::runner::run_experiment;
use crate::store::{unix_milliseconds, Store};
use crate::telemetry::build_collectors;

const USAGE: &str = "\
inference-profiler <command> [options]

  validate     --config FILE
  run          --config FILE --database FILE [--output-dir DIR] [--baseline ID]
  simulate     --config FILE --mock-profile FILE --database FILE [--output-dir DIR] [--baseline ID]
  report       --database FILE --experiment ID [--baseline ID] [--output-dir DIR]
  list         --database FILE
  mock-server  --bind ADDRESS --mock-profile FILE
  version
  help";

pub fn run(arguments: &[String], output: &mut dyn Write) -> Result<(), ProfilerError> {
    let Some((command, remainder)) = arguments.split_first() else {
        return Err(ProfilerError::Usage(format!("no command given\n\n{USAGE}")));
    };
    match command.as_str() {
        "validate" => validate(&Options::parse(remainder, &["config"])?, output),
        "run" => {
            let allowed = ["config", "database", "output-dir", "baseline"];
            measure(&Options::parse(remainder, &allowed)?, output)
        }
        "simulate" => {
            let allowed = [
                "config",
                "mock-profile",
                "database",
                "output-dir",
                "baseline",
            ];
            simulate(&Options::parse(remainder, &allowed)?, output)
        }
        "report" => {
            let allowed = ["database", "experiment", "baseline", "output-dir"];
            report(&Options::parse(remainder, &allowed)?, output)
        }
        "list" => list(&Options::parse(remainder, &["database"])?, output),
        "mock-server" => {
            let allowed = ["bind", "mock-profile"];
            serve_mock(&Options::parse(remainder, &allowed)?, output)
        }
        "version" => emit(output, PROFILER_VERSION),
        "help" => emit(output, USAGE),
        unknown => Err(ProfilerError::Usage(format!(
            "unknown command {unknown}\n\n{USAGE}"
        ))),
    }
}

struct Options {
    values: BTreeMap<String, String>,
}

impl Options {
    fn parse(arguments: &[String], allowed: &[&str]) -> Result<Self, ProfilerError> {
        let mut values = BTreeMap::new();
        let mut remaining = arguments.iter();
        while let Some(argument) = remaining.next() {
            let name = argument.strip_prefix("--").unwrap_or("");
            if !allowed.contains(&name) {
                return Err(ProfilerError::Usage(format!(
                    "unrecognized argument {argument}"
                )));
            }
            let Some(value) = remaining.next() else {
                return Err(ProfilerError::Usage(format!("{argument} requires a value")));
            };
            if values.insert(name.to_string(), value.to_string()).is_some() {
                return Err(ProfilerError::Usage(format!("{argument} was repeated")));
            }
        }
        Ok(Options { values })
    }

    fn optional(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(|value| value.as_str())
    }

    fn required(&self, name: &str) -> Result<&str, ProfilerError> {
        self.optional(name)
            .ok_or_else(|| ProfilerError::Usage(format!("--{name} is required")))
    }

    fn path(&self, name: &str) -> Result<&Path, ProfilerError> {
        self.required(name).map(Path::new)
    }

    fn identifier(&self, name: &str) -> Result<Option<i64>, ProfilerError> {
        let Some(text) = self.optional(name) else {
            return Ok(None);
        };
        match text.parse::<i64>() {
            Ok(identifier) => Ok(Some(identifier)),
            Err(_) => Err(ProfilerError::Usage(format!("--{name} must be an integer"))),
        }
    }
}

fn validate(options: &Options, output: &mut dyn Write) -> Result<(), ProfilerError> {
    let config = ExperimentConfig::load(options.path("config")?)?;
    let cells: Vec<Json> = build_plan(&config.workload)
        .iter()
        .map(|cell| cell_to_json(&cell.spec))
        .collect();
    let summary = Json::object(vec![
        ("config_sha256", config.fingerprint().into()),
        ("execution_plan", cells.into()),
    ]);
    emit(output, summary.to_pretty_string().trim_end())
}

fn measure(options: &Options, output: &mut dyn Write) -> Result<(), ProfilerError> {
    let config = ExperimentConfig::load(options.path("config")?)?;
    let store = Store::create(options.path("database")?)?;
    let collectors = build_collectors(&config.telemetry);
    let run_nonce = unix_milliseconds().unsigned_abs();
    let experiment_id = run_experiment(&config, &store, collectors, run_nonce)?;
    publish(&store, experiment_id, options, output)
}

fn simulate(options: &Options, output: &mut dyn Write) -> Result<(), ProfilerError> {
    let config = ExperimentConfig::load(options.path("config")?)?;
    if config.declared_evidence != EvidenceClass::Simulated {
        return Err(ProfilerError::Configuration(
            "simulate requires declared_evidence to be simulated".to_string(),
        ));
    }
    let endpoint =
        Endpoint::parse(&config.target.base_url).map_err(ProfilerError::Configuration)?;
    let profile = MockProfile::load(options.path("mock-profile")?)?;
    let _server = MockServer::start(&endpoint.authority, profile)?;
    measure(options, output)
}

fn report(options: &Options, output: &mut dyn Write) -> Result<(), ProfilerError> {
    let store = Store::open(options.path("database")?)?;
    let Some(experiment_id) = options.identifier("experiment")? else {
        return Err(ProfilerError::Usage("--experiment is required".to_string()));
    };
    publish(&store, experiment_id, options, output)
}

fn publish(
    store: &Store,
    experiment_id: i64,
    options: &Options,
    output: &mut dyn Write,
) -> Result<(), ProfilerError> {
    let record = store.load_experiment(experiment_id)?;
    let baseline = match options.identifier("baseline")? {
        Some(identifier) => Some(store.load_experiment(identifier)?),
        None => None,
    };
    let report = build_report(&record, baseline.as_ref());
    let Some(directory) = options.optional("output-dir") else {
        return emit(output, report.document.to_pretty_string().trim_end());
    };
    let directory = Path::new(directory);
    fs::create_dir_all(directory).map_err(|source| ProfilerError::Io {
        context: format!("creating {}", directory.display()),
        source,
    })?;
    let mut written = Vec::new();
    for (extension, content) in [
        ("json", report.document.to_pretty_string()),
        ("csv", report.table),
    ] {
        let path = directory.join(format!("experiment-{experiment_id}.{extension}"));
        fs::write(&path, content).map_err(|source| ProfilerError::Io {
            context: format!("writing {}", path.display()),
            source,
        })?;
        written.push(path.display().to_string());
    }
    let summary = Json::object(vec![
        ("experiment_id", experiment_id.into()),
        (
            "evidence_class",
            record.header.evidence_class.as_str().into(),
        ),
        ("reports", written.into()),
    ]);
    emit(output, &summary.to_string())
}

fn list(options: &Options, output: &mut dyn Write) -> Result<(), ProfilerError> {
    let store = Store::open(options.path("database")?)?;
    for header in store.list_experiments()? {
        let line = Json::object(vec![
            ("experiment_id", header.experiment_id.into()),
            ("name", header.name.into()),
            ("status", header.status.as_str().into()),
            ("evidence_class", header.evidence_class.as_str().into()),
            ("config_sha256", header.config_sha256.into()),
            ("started_unix_ms", header.started_unix_ms.into()),
        ]);
        emit(output, &line.to_string())?;
    }
    Ok(())
}

fn serve_mock(options: &Options, output: &mut dyn Write) -> Result<(), ProfilerError> {
    let profile = MockProfile::load(options.path("mock-profile")?)?;
    let mut server = MockServer::start(options.required("bind")?, profile)?;
    let announcement = Json::object(vec![("base_url", server.base_url().into())]);
    emit(output, &announcement.to_string())?;
    server.wait();
    Ok(())
}

fn emit(output: &mut dyn Write, text: &str) -> Result<(), ProfilerError> {
    writeln!(output, "{text}").map_err(|source| ProfilerError::Io {
        context: "writing output".to_string(),
        source,
    })
}
