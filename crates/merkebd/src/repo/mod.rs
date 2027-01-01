pub mod agents;
pub mod alerts;
pub mod apps;
pub mod audit;
pub mod databases;
pub mod domains;
pub mod instances;
pub mod jobs;
pub mod logs;
pub mod metrics;
pub mod mounts;
pub mod registries;
pub mod releases;
pub mod secrets;
pub mod settings;
pub mod teams;
pub mod tunnels;
pub mod users;

/// Turn a text column into an enum, reporting bad data as a decode error.
pub(crate) fn parse_column<T>(value: String) -> Result<T, sqlx::Error>
where
    T: std::str::FromStr<Err = String>,
{
    value
        .parse::<T>()
        .map_err(|e| sqlx::Error::Decode(e.into()))
}
