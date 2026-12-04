use crate::cli::Cli;
use crate::config::{Config, ConfigFormat};
use crate::error::{AppError, ConfigError};
use clap::Subcommand;
use directories::BaseDirs;
use std::io::Write;
use std::path::{Path, PathBuf};
use url::Url;

/// Endpoint the client templates ship with; both templates replace it with the
/// endpoint this instance serves.
const TEMPLATE_ENDPOINT: &str = "http://127.0.0.1:8080/maven";
const GRADLE_INIT: &str = include_str!("../../../config-examples/gradle.init.gradle");
const MAVEN_SETTINGS: &str = include_str!("../../../config-examples/maven-settings.xml");

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Create a minimal example configuration without overwriting an existing file
    Init {
        /// Destination path; defaults to ./maven-haste.yaml
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,

        /// Format of the generated file; defaults to YAML, or the extension of PATH when given
        #[arg(short, long, value_enum)]
        format: Option<ConfigFormat>,
    },

    /// Validate the configuration and storage access, then exit
    Check,

    /// Print the fully resolved effective configuration
    Show,

    /// Print the minimal example configuration in the requested format
    Example {
        /// Format of the printed example
        #[arg(short, long, value_enum, default_value = "yaml")]
        format: ConfigFormat,
    },

    /// Write the JSON schema describing the configuration
    Schema {
        /// Destination path; defaults to standard output
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
    },

    /// Print or install the build-tool hook that routes dependencies through this proxy
    Client {
        #[command(subcommand)]
        command: ClientCommand,
    },
}

/// Client-side hooks for the build tools that read this proxy.
#[derive(Debug, Subcommand)]
pub enum ClientCommand {
    /// Gradle init script that resolves dependency, plugin, and buildscript repositories through the proxy
    Gradle {
        /// Endpoint to point at; defaults to the endpoint of the loaded configuration
        #[arg(long, value_name = "URL")]
        url: Option<String>,

        /// Write the script to the Gradle init.d directory of the current user
        #[arg(long)]
        install: bool,
    },

    /// Maven settings that mirror external repositories through the proxy
    Maven {
        /// Endpoint to point at; defaults to the endpoint of the loaded configuration
        #[arg(long, value_name = "URL")]
        url: Option<String>,

        /// Write the settings to ~/.m2/settings.xml
        #[arg(long)]
        install: bool,
    },
}

impl ConfigCommand {
    pub async fn execute(&self, cli: &Cli) -> Result<(), AppError> {
        match self {
            ConfigCommand::Init { path, format } => {
                let destination = path.as_deref().or(cli.config.as_deref());
                let path = initialize_config(destination, *format)?;
                println!("created minimal example configuration: {}", path.display());
                println!("next: maven-haste config check --config {}", path.display());
                println!("then: maven-haste run --config {}", path.display());
                println!(
                    "then (optional): maven-haste config schema -o ./maven-haste.schema.json  # IDE and AI tool hints"
                );
                Ok(())
            }
            ConfigCommand::Check => {
                let loaded = Config::load(cli)?;
                for warning in &loaded.warnings {
                    println!("warning: {warning}");
                }
                let storage = crate::storage::prepare(&loaded.config.storage).await?;
                if loaded.config.logging.enabled {
                    crate::logging::validate_directory(&loaded.config.logging)?;
                }
                let database = crate::db::Database::open(loaded.config.storage.db_path()).await?;
                database.ping().await?;
                crate::upstream::UpstreamClient::new(
                    loaded.config.repositories.clone(),
                    &loaded.config.upstream,
                    &loaded.config.circuit_breaker,
                )?;
                println!("configuration is valid: {}", loaded.path.display());
                println!(
                    "storage is ready: {} ({})",
                    loaded.config.storage.root.display(),
                    if storage.case_sensitive {
                        "case-sensitive"
                    } else {
                        "case-insensitive"
                    }
                );
                println!(
                    "database is ready: {}",
                    loaded.config.storage.db_path().display()
                );
                println!(
                    "start the proxy: maven-haste run --config {}",
                    loaded.path.display()
                );
                Ok(())
            }
            ConfigCommand::Show => {
                let loaded = Config::load(cli)?;
                for warning in &loaded.warnings {
                    eprintln!("warning: {warning}");
                }

                print!("{}", toml::to_string_pretty(&loaded.config.redacted())?);
                Ok(())
            }
            ConfigCommand::Example { format } => {
                print!("{}", crate::config::example_config(*format));
                Ok(())
            }
            ConfigCommand::Client { command } => command.execute(cli),
            ConfigCommand::Schema { output } => {
                let schema = serde_json::to_string_pretty(&crate::config::generated_schema())?;
                match output {
                    Some(path) => {
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .create(true)
                            .truncate(true)
                            .open(path)
                            .map_err(|error| {
                                AppError::Runtime(format!(
                                    "failed to write configuration schema: {error}"
                                ))
                            })?;
                        file.write_all(schema.as_bytes())
                            .and_then(|()| file.sync_all())
                            .map_err(|error| {
                                AppError::Runtime(format!(
                                    "failed to write configuration schema: {error}"
                                ))
                            })?;
                    }
                    None => print!("{schema}"),
                }
                Ok(())
            }
        }
    }
}

impl ClientCommand {
    fn execute(&self, cli: &Cli) -> Result<(), AppError> {
        match self {
            Self::Gradle { url, install } => {
                run_client(ClientTool::Gradle, url.as_deref(), *install, cli)
            }
            Self::Maven { url, install } => {
                run_client(ClientTool::Maven, url.as_deref(), *install, cli)
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ClientTool {
    Gradle,
    Maven,
}

impl ClientTool {
    fn template(self) -> &'static str {
        match self {
            Self::Gradle => GRADLE_INIT,
            Self::Maven => MAVEN_SETTINGS,
        }
    }

    /// The template with this instance's endpoint in place of the shipped one.
    fn render(self, endpoint: &str) -> String {
        self.template().replace(TEMPLATE_ENDPOINT, endpoint)
    }

    /// Where `--install` writes when no path is given.
    fn install_path(self) -> Result<PathBuf, AppError> {
        let home = BaseDirs::new()
            .map(|dirs| dirs.home_dir().to_owned())
            .ok_or_else(|| AppError::Runtime("failed to locate the home directory".to_owned()))?;
        Ok(match self {
            Self::Gradle => gradle_user_home(&home)
                .join("init.d")
                .join("maven-haste.gradle"),
            Self::Maven => home.join(".m2").join("settings.xml"),
        })
    }
}

fn gradle_user_home(home: &Path) -> PathBuf {
    std::env::var_os("GRADLE_USER_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".gradle"))
}

fn run_client(
    tool: ClientTool,
    url: Option<&str>,
    install: bool,
    cli: &Cli,
) -> Result<(), AppError> {
    let endpoint = resolve_endpoint(url, cli)?;
    let rendered = tool.render(&endpoint);
    if !install {
        print!("{rendered}");
        return Ok(());
    }
    let path = tool.install_path()?;
    write_new(&path, &rendered)?;
    println!("wrote {}", path.display());
    Ok(())
}

/// The endpoint a client should use: an explicit `--url`, otherwise the one the
/// loaded configuration serves, otherwise the documented default.
fn resolve_endpoint(url: Option<&str>, cli: &Cli) -> Result<String, AppError> {
    if let Some(url) = url {
        let parsed = Url::parse(url)
            .map_err(|error| AppError::Runtime(format!("invalid --url {url:?}: {error}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(AppError::Runtime(format!(
                "--url must use http or https: {url}"
            )));
        }
        return Ok(url.trim_end_matches('/').to_owned());
    }
    let path = match Config::resolve_path(cli) {
        Ok(path) => path,
        Err(_) if cli.config.is_none() => return Ok(TEMPLATE_ENDPOINT.to_owned()),
        Err(error) => return Err(error.into()),
    };
    let loaded = Config::load_path(&path, cli.bind)?;
    Ok(super::endpoint_url(
        loaded.config.server.bind,
        &loaded.config.server.base_path,
    ))
}

fn write_new(path: &Path, content: &str) -> Result<(), AppError> {
    if path.exists() {
        return Err(AppError::Runtime(format!(
            "{} already exists; remove it first or merge the printed configuration yourself",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            AppError::Runtime(format!("failed to create {}: {error}", parent.display()))
        })?;
    }
    std::fs::write(path, content)
        .map_err(|error| AppError::Runtime(format!("failed to write {}: {error}", path.display())))
}

/// Resolves the destination and format for `config init`. A path decides its
/// format by extension; `--format` alone picks the default file name for that
/// format; both together must agree.
fn initialize_config(
    destination: Option<&Path>,
    requested: Option<ConfigFormat>,
) -> Result<PathBuf, AppError> {
    let default_path = crate::config::default_config_path()?;
    let (path, format) = match (destination, requested) {
        (Some(path), Some(requested)) => {
            let path = resolve_destination(&default_path, path);
            let actual = crate::config::format_for_path(&path)?;
            if actual != requested {
                return Err(AppError::Config(ConfigError::new(format!(
                    "--format {} does not match the extension of {}, which is {}",
                    requested.name(),
                    path.display(),
                    actual.name()
                ))));
            }
            (path, actual)
        }
        (Some(path), None) => {
            let path = resolve_destination(&default_path, path);
            let format = crate::config::format_for_path(&path)?;
            (path, format)
        }
        (None, Some(requested)) => {
            let path = default_path
                .parent()
                .expect("current directory configuration path has a parent")
                .join(requested.default_file_name());
            (path, requested)
        }
        (None, None) => (default_path, ConfigFormat::Yaml),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            AppError::Runtime(format!(
                "failed to create configuration directory {}: {error}",
                parent.display()
            ))
        })?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| {
            AppError::Runtime(format!(
                "refusing to create configuration {}: {error}",
                path.display()
            ))
        })?;
    file.write_all(crate::config::example_config(format).as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| {
            AppError::Runtime(format!(
                "failed to write configuration {}: {error}",
                path.display()
            ))
        })?;
    Ok(path)
}

fn resolve_destination(default_path: &Path, destination: &Path) -> PathBuf {
    if destination.is_absolute() {
        destination.to_owned()
    } else {
        default_path
            .parent()
            .expect("current directory configuration path has a parent")
            .join(destination)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_the_configured_endpoint_into_both_templates() {
        for tool in [ClientTool::Gradle, ClientTool::Maven] {
            assert!(
                tool.template().contains(TEMPLATE_ENDPOINT),
                "{tool:?} keeps the endpoint it replaces"
            );
            let rendered = tool.render("http://10.0.0.5:9000/maven");
            assert!(
                rendered.contains("http://10.0.0.5:9000/maven"),
                "{rendered}"
            );
            assert!(!rendered.contains(TEMPLATE_ENDPOINT), "{rendered}");
        }
    }

    #[test]
    fn writes_only_where_nothing_exists() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("init.d").join("maven-haste.gradle");
        write_new(&path, "first").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");

        let error = write_new(&path, "second").unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "first",
            "an existing file keeps its content"
        );
    }
}
