use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type ConnectionId = Uuid;
pub type FolderId = Uuid;

/// Maximum nesting depth for connection folders (root folder = depth 1).
pub const MAX_FOLDER_DEPTH: usize = 5;

/// A folder node in the connection tree. Folders hold only other folders and
/// connections; `parent_id == None` means the folder sits at the top level.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Folder {
    pub id: FolderId,
    pub name: String,
    #[serde(default)]
    pub parent_id: Option<FolderId>,
    #[serde(default)]
    pub order: i64,
    /// Everything the folder holds is on its way out, the folder included.
    ///
    /// Held on the folder as well as on each connection under it, rather than
    /// worked out from them: a folder with nothing in it can be deprecated
    /// too, and a connection moved into a deprecated folder should keep
    /// whatever it was marked as until someone says otherwise.
    #[serde(default)]
    pub deprecated: bool,
}

impl Folder {
    pub fn new(name: String, parent_id: Option<FolderId>, order: i64) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            parent_id,
            order,
            deprecated: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DatabaseDriver {
    MySQL,
    PostgreSQL,
    SQLite,
    ClickHouse,
    Redis,
    MongoDB,
    Cassandra,
    Aerospike,
    SqlServer,
    MariaDb,
    CockroachDb,
    Elasticsearch,
    OpenSearch,
    Neo4j,
    Trino,
    DynamoDb,
    InfluxDb,
    Snowflake,
    BigQuery,
    TiDb,
    StarRocks,
    Doris,
    SingleStore,
    TimescaleDb,
    YugabyteDb,
    Greenplum,
    QuestDb,
    Redshift,
    Valkey,
    Kafka,
    Couchbase,
    SurrealDb,
    Etcd,
    Databricks,
    SapHana,
    Oracle,
    DuckDb,
}

impl fmt::Display for DatabaseDriver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DatabaseDriver::MySQL => write!(formatter, "MySQL"),
            DatabaseDriver::PostgreSQL => write!(formatter, "PostgreSQL"),
            DatabaseDriver::SQLite => write!(formatter, "SQLite"),
            DatabaseDriver::ClickHouse => write!(formatter, "ClickHouse"),
            DatabaseDriver::Redis => write!(formatter, "Redis"),
            DatabaseDriver::MongoDB => write!(formatter, "MongoDB"),
            DatabaseDriver::Cassandra => write!(formatter, "Cassandra"),
            DatabaseDriver::Aerospike => write!(formatter, "Aerospike"),
            DatabaseDriver::SqlServer => write!(formatter, "SQL Server"),
            DatabaseDriver::MariaDb => write!(formatter, "MariaDB"),
            DatabaseDriver::CockroachDb => write!(formatter, "CockroachDB"),
            DatabaseDriver::Elasticsearch => write!(formatter, "Elasticsearch"),
            DatabaseDriver::OpenSearch => write!(formatter, "OpenSearch"),
            DatabaseDriver::Neo4j => write!(formatter, "Neo4j"),
            DatabaseDriver::Trino => write!(formatter, "Trino"),
            DatabaseDriver::DynamoDb => write!(formatter, "DynamoDB"),
            DatabaseDriver::InfluxDb => write!(formatter, "InfluxDB"),
            DatabaseDriver::Snowflake => write!(formatter, "Snowflake"),
            DatabaseDriver::BigQuery => write!(formatter, "BigQuery"),
            DatabaseDriver::TiDb => write!(formatter, "TiDB"),
            DatabaseDriver::StarRocks => write!(formatter, "StarRocks"),
            DatabaseDriver::Doris => write!(formatter, "Apache Doris"),
            DatabaseDriver::SingleStore => write!(formatter, "SingleStore"),
            DatabaseDriver::TimescaleDb => write!(formatter, "TimescaleDB"),
            DatabaseDriver::YugabyteDb => write!(formatter, "YugabyteDB"),
            DatabaseDriver::Greenplum => write!(formatter, "Greenplum"),
            DatabaseDriver::QuestDb => write!(formatter, "QuestDB"),
            DatabaseDriver::Redshift => write!(formatter, "Amazon Redshift"),
            DatabaseDriver::Valkey => write!(formatter, "Valkey"),
            DatabaseDriver::Kafka => write!(formatter, "Apache Kafka"),
            DatabaseDriver::Couchbase => write!(formatter, "Couchbase"),
            DatabaseDriver::SurrealDb => write!(formatter, "SurrealDB"),
            DatabaseDriver::Etcd => write!(formatter, "etcd"),
            DatabaseDriver::Databricks => write!(formatter, "Databricks"),
            DatabaseDriver::SapHana => write!(formatter, "SAP HANA"),
            DatabaseDriver::Oracle => write!(formatter, "Oracle"),
            DatabaseDriver::DuckDb => write!(formatter, "DuckDB"),
        }
    }
}

impl DatabaseDriver {
    /// The SSL mode a new connection of this kind starts with. MySQL 8 lets a
    /// `caching_sha2_password` account in only over TLS until the server has
    /// cached its password, so an unencrypted default fails the first connect.
    /// The others that start with `Require` are installed with TLS on. MariaDB
    /// has it on by itself only since 11.4, and its accounts do not insist. Neo4j,
    /// Trino and InfluxDB are installed without it, on the ports used here, and so is
    /// DynamoDB Local; Amazon's own DynamoDB is reached over TLS whatever is chosen.
    /// Snowflake, BigQuery and Databricks are services on the internet with
    /// certificates that anyone can check. Redshift is one too, with a certificate
    /// that is signed by Amazon's own authority.
    pub fn default_ssl_mode(self) -> SslMode {
        match self {
            DatabaseDriver::MySQL
            | DatabaseDriver::SqlServer
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Redshift => SslMode::Require,
            DatabaseDriver::Snowflake | DatabaseDriver::BigQuery | DatabaseDriver::Databricks => {
                SslMode::VerifyFull
            }
            DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::MariaDb
            | DatabaseDriver::Neo4j
            | DatabaseDriver::Trino
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::TiDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle
            | DatabaseDriver::DuckDb => SslMode::Disabled,
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            DatabaseDriver::MySQL => 3306,
            DatabaseDriver::PostgreSQL => 5432,
            DatabaseDriver::SQLite => 0,
            DatabaseDriver::ClickHouse => 8123,
            DatabaseDriver::Redis => 6379,
            DatabaseDriver::MongoDB => 27017,
            DatabaseDriver::Cassandra => 9042,
            DatabaseDriver::Aerospike => 3000,
            DatabaseDriver::SqlServer => 1433,
            DatabaseDriver::MariaDb => 3306,
            DatabaseDriver::CockroachDb => 26257,
            DatabaseDriver::Elasticsearch | DatabaseDriver::OpenSearch => 9200,
            DatabaseDriver::Neo4j => 7474,
            DatabaseDriver::Trino => 8080,
            DatabaseDriver::DynamoDb => 8000,
            DatabaseDriver::InfluxDb => 8086,
            DatabaseDriver::Snowflake | DatabaseDriver::BigQuery | DatabaseDriver::Databricks => {
                443
            }
            DatabaseDriver::TiDb => 4000,
            DatabaseDriver::StarRocks | DatabaseDriver::Doris => 9030,
            DatabaseDriver::SingleStore => 3306,
            DatabaseDriver::TimescaleDb | DatabaseDriver::Greenplum => 5432,
            DatabaseDriver::YugabyteDb => 5433,
            DatabaseDriver::QuestDb => 8812,
            DatabaseDriver::Redshift => 5439,
            DatabaseDriver::Valkey => 6379,
            DatabaseDriver::Kafka => 9092,
            DatabaseDriver::Couchbase => 8093,
            DatabaseDriver::SurrealDb => 8000,
            DatabaseDriver::Etcd => 2379,
            DatabaseDriver::SapHana => 30015,
            DatabaseDriver::Oracle => 1521,
            DatabaseDriver::DuckDb => 0,
        }
    }

    /// The host a new connection of this kind starts with: this machine, or the
    /// address a service has for everybody.
    pub fn default_host(self) -> &'static str {
        match self {
            DatabaseDriver::BigQuery => "bigquery.googleapis.com",
            DatabaseDriver::Snowflake | DatabaseDriver::Databricks | DatabaseDriver::DuckDb => "",
            DatabaseDriver::MySQL
            | DatabaseDriver::PostgreSQL
            | DatabaseDriver::SQLite
            | DatabaseDriver::ClickHouse
            | DatabaseDriver::Redis
            | DatabaseDriver::MongoDB
            | DatabaseDriver::Cassandra
            | DatabaseDriver::Aerospike
            | DatabaseDriver::SqlServer
            | DatabaseDriver::MariaDb
            | DatabaseDriver::CockroachDb
            | DatabaseDriver::Elasticsearch
            | DatabaseDriver::OpenSearch
            | DatabaseDriver::Neo4j
            | DatabaseDriver::Trino
            | DatabaseDriver::DynamoDb
            | DatabaseDriver::InfluxDb
            | DatabaseDriver::TiDb
            | DatabaseDriver::StarRocks
            | DatabaseDriver::Doris
            | DatabaseDriver::SingleStore
            | DatabaseDriver::TimescaleDb
            | DatabaseDriver::YugabyteDb
            | DatabaseDriver::Greenplum
            | DatabaseDriver::QuestDb
            | DatabaseDriver::Redshift
            | DatabaseDriver::Valkey
            | DatabaseDriver::Kafka
            | DatabaseDriver::Couchbase
            | DatabaseDriver::SurrealDb
            | DatabaseDriver::Etcd
            | DatabaseDriver::SapHana
            | DatabaseDriver::Oracle => "127.0.0.1",
        }
    }

    pub fn is_file_based(self) -> bool {
        matches!(self, DatabaseDriver::SQLite | DatabaseDriver::DuckDb)
    }

    /// Whether a file-based database can do without the file and live in memory.
    pub fn runs_in_memory(self) -> bool {
        matches!(self, DatabaseDriver::DuckDb)
    }
}

/// SSL/TLS mode for network drivers that support encrypted connections
/// (see [`DatabaseDriver::supports_ssl_mode`]). Maps onto each driver's native SSL mode enum at
/// connect time — see `DatabaseDriver`-specific connect-options builders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SslMode {
    /// Establish an unencrypted connection.
    #[default]
    Disabled,
    /// Require an encrypted connection; fail if one cannot be established.
    Require,
    /// Require encryption and verify the server certificate against `ssl_ca_path`.
    VerifyCa,
    /// Like `VerifyCa`, but also verify the server host name matches the certificate.
    VerifyFull,
}

/// How a client of Apache Kafka proves who it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaslMechanism {
    /// The brokers let anyone in, or know the client by its TLS certificate.
    #[default]
    None,
    Plain,
    ScramSha256,
    ScramSha512,
}

impl SaslMechanism {
    /// The name the brokers know it by.
    pub fn name(self) -> Option<&'static str> {
        match self {
            SaslMechanism::None => None,
            SaslMechanism::Plain => Some("PLAIN"),
            SaslMechanism::ScramSha256 => Some("SCRAM-SHA-256"),
            SaslMechanism::ScramSha512 => Some("SCRAM-SHA-512"),
        }
    }
}

/// How the SSH tunnel authenticates to the bastion host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SshAuthMethod {
    #[default]
    KeyFile,
    Password,
}

/// Which `kubectl` operation the Kubernetes tunnel uses. The user picks this
/// explicitly based on which RBAC verb their account has (`portforward` or
/// `exec`) -- there is no automatic detection or fallback between the two.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KubernetesTunnelModeKind {
    #[default]
    PortForward,
    Exec,
}

/// The relay binary `KubernetesTunnelModeKind::Exec` runs inside the target
/// container to bridge its stdio to a TCP connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KubernetesRelayCommandKind {
    #[default]
    Socat,
    Nc,
}

/// What the Kubernetes tunnel forwards to or execs into.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum KubernetesTargetKind {
    #[default]
    Pod,
    Service,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: ConnectionId,
    pub label: String,
    pub driver: DatabaseDriver,
    /// Host/IP for network drivers; file path for file-based drivers (SQLite,
    /// DuckDB), where an empty one is a DuckDB database in memory. Kafka and etcd
    /// take several separated by commas, each with a port of its own or `port`.
    pub host: String,
    pub port: u16,
    /// Databricks has no users here: this is the warehouse, by id or HTTP path.
    pub username: String,
    pub password: String,
    /// Where the server has levels above a table, some of them: `catalog.schema` for
    /// Databricks, `bucket.scope` for Couchbase, `namespace/database` for SurrealDB.
    /// Oracle's is the service name, or `:SID`.
    pub database: Option<String>,
    #[serde(default = "default_true")]
    pub auto_connect: bool,
    #[serde(default)]
    pub ssh_host: Option<String>,
    #[serde(default = "default_22")]
    pub ssh_port: u16,
    #[serde(default)]
    pub ssh_username: Option<String>,
    #[serde(default)]
    pub ssh_private_key_path: Option<String>,
    /// Chooses between `ssh_private_key_path` and `ssh_password` for tunnel auth.
    #[serde(default)]
    pub ssh_auth_method: SshAuthMethod,
    /// Plaintext only in memory; redacted to empty before the connection tree
    /// is written to disk, same as `password`. The real secret lives in the
    /// OS keychain.
    #[serde(default)]
    pub ssh_password: String,
    #[serde(default)]
    pub ssl_mode: SslMode,
    #[serde(default)]
    pub ssl_ca_path: Option<String>,
    #[serde(default)]
    pub ssl_client_cert_path: Option<String>,
    #[serde(default)]
    pub ssl_client_key_path: Option<String>,
    /// Kubeconfig context name; presence gates whether the Kubernetes tunnel
    /// is used, the same way `ssh_host.is_some()` gates the SSH tunnel.
    #[serde(default)]
    pub k8s_context: Option<String>,
    #[serde(default = "default_k8s_namespace")]
    pub k8s_namespace: String,
    /// Overrides `kubectl`'s default kubeconfig lookup (`~/.kube/config`)
    /// when set.
    #[serde(default)]
    pub k8s_kubeconfig_path: Option<String>,
    #[serde(default)]
    pub k8s_tunnel_mode: KubernetesTunnelModeKind,
    /// Only meaningful when `k8s_tunnel_mode` is `Exec` -- `kubectl exec`
    /// only ever targets a pod, never a service.
    #[serde(default)]
    pub k8s_relay_command: KubernetesRelayCommandKind,
    #[serde(default)]
    pub k8s_target_kind: KubernetesTargetKind,
    /// Pod or Service name, per `k8s_target_kind`.
    #[serde(default)]
    pub k8s_target_name: String,
    /// Legacy flat folder name, kept only so old config files still load. New
    /// code groups by `folder_id`; migration converts this into a `Folder`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Parent folder, or `None` for a top-level connection.
    #[serde(default)]
    pub folder_id: Option<FolderId>,
    /// Sort order within the parent folder (or the top level).
    #[serde(default)]
    pub order: i64,
    /// Optional hex color (e.g. `"#e74c3c"`) identifying the environment
    /// (LOCAL / STAGE / PROD). Shown as a colored circle next to the connection.
    #[serde(default)]
    pub env_color: Option<String>,
    /// When set, every write path for this connection (grid edits, row
    /// insert/delete, DDL/DML execution, Drop/Truncate, agent writes) is
    /// rejected instead of reaching the database.
    #[serde(default)]
    pub read_only: bool,
    /// How long a transaction on this connection may sit with nothing
    /// happening before it is given up on, in minutes.
    ///
    /// Belongs to the connection rather than to the editor because the
    /// tolerance is the server's, not the reader's: minutes of held locks on a
    /// shared production server is a different thing from minutes on a local
    /// copy nobody else is using.
    ///
    /// Zero means no limit, and is deliberately expressible -- somebody
    /// stepping through a migration by hand has a real reason to want one --
    /// but it turns off the guard against an abandoned transaction as well, so
    /// nothing chooses it by default.
    #[serde(default = "default_transaction_idle_minutes")]
    pub transaction_idle_minutes: u64,
    /// How long a result may go without a row before this connection gives up
    /// on it, in seconds.
    ///
    /// A guard against a connection that has died without saying so, not
    /// against a slow query: it is measured between rows, so a result that
    /// takes an hour to arrive is never cut short as long as rows keep coming.
    /// The right number is the server's and the network's, not the reader's --
    /// a warehouse behind a tunnel may think for minutes before the first row.
    ///
    /// Zero means no limit, and is deliberately expressible.
    #[serde(default = "default_row_stall_seconds")]
    pub row_stall_seconds: u64,
    /// Marks a connection nobody should be reaching for any more.
    ///
    /// It still connects and still answers: a deprecated connection is one on
    /// its way out, not one that is gone, and the work of moving off it needs
    /// it to keep working. All this does is say so wherever the connection is
    /// named, so that reaching for it out of habit is a decision rather than
    /// an accident.
    #[serde(default)]
    pub deprecated: bool,
    /// The Snowflake warehouse that runs the queries, or the user's own default.
    #[serde(default)]
    pub warehouse: Option<String>,
    /// The Snowflake role the queries run with, or the user's own default.
    #[serde(default)]
    pub role: Option<String>,
    /// A file with the secret itself: Snowflake's private key, whose passphrase is
    /// `password`, or Google's key of a service account or application-default
    /// credentials. Only the path is saved.
    #[serde(default)]
    pub credentials_path: Option<String>,
    /// The Google Cloud project that pays for the queries, where it is not the one
    /// that `database` names.
    #[serde(default)]
    pub billing_project: Option<String>,
    /// BigQuery refuses, without a charge, a query that would be billed for more
    /// than this many gibibytes. Zero means no limit.
    #[serde(default = "default_billing_cap_gibibytes")]
    pub billing_cap_gibibytes: u64,
    /// How `username` and `password` are sent to the brokers of Apache Kafka.
    #[serde(default)]
    pub sasl_mechanism: SaslMechanism,
}

impl ConnectionConfig {
    /// The entry of the tree that a name without a database belongs to. On SQL
    /// Server the tree lists the schemas of `database`, which is itself none of
    /// them, and so it does for PostgreSQL, DuckDB, Oracle and SAP HANA. The last two give
    /// every user a schema of the same name, in upper case unless it was quoted.
    pub fn starting_database(&self) -> Option<String> {
        match (self.driver, self.driver.default_schema()) {
            (_, Some(schema)) => Some(schema.to_string()),
            (DatabaseDriver::Oracle | DatabaseDriver::SapHana, _) => {
                // An administrator of Oracle signs in as `sys as sysdba`.
                let user = self.username.split_whitespace().next()?;
                Some(user.to_uppercase())
            }
            _ => self.database.clone(),
        }
    }

    pub fn uses_ssh(&self) -> bool {
        self.ssh_host.is_some()
    }

    pub fn uses_kubernetes_tunnel(&self) -> bool {
        self.k8s_context.is_some()
    }

    /// How long a transaction here may sit idle, or nothing where no limit was
    /// asked for.
    pub fn transaction_idle_limit(&self) -> Option<std::time::Duration> {
        (self.transaction_idle_minutes > 0)
            .then(|| std::time::Duration::from_secs(self.transaction_idle_minutes * 60))
    }

    /// How long a result here may go without a row, or nothing where no limit
    /// was asked for.
    pub fn row_stall_limit(&self) -> Option<std::time::Duration> {
        (self.row_stall_seconds > 0).then(|| std::time::Duration::from_secs(self.row_stall_seconds))
    }
}

/// Half an hour, which is long enough to read a result and decide, and short
/// enough that a transaction forgotten over lunch is not still holding locks
/// when somebody else needs the rows.
fn default_transaction_idle_minutes() -> u64 {
    30
}

/// A minute, which is long enough for a server to think before the first row of
/// a heavy result and short enough that a connection that died without saying
/// so is noticed rather than waited on.
fn default_row_stall_seconds() -> u64 {
    60
}

/// A few cents at BigQuery's list price, and enough for most tables.
fn default_billing_cap_gibibytes() -> u64 {
    10
}

fn default_true() -> bool {
    true
}

fn default_22() -> u16 {
    22
}

fn default_k8s_namespace() -> String {
    "default".to_string()
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            label: String::from("New Connection"),
            deprecated: false,
            transaction_idle_minutes: default_transaction_idle_minutes(),
            row_stall_seconds: default_row_stall_seconds(),
            driver: DatabaseDriver::MySQL,
            host: String::from("localhost"),
            port: 3306,
            username: String::from("root"),
            password: String::new(),
            database: None,
            auto_connect: true,
            ssh_host: None,
            ssh_port: 22,
            ssh_username: None,
            ssh_private_key_path: None,
            ssh_auth_method: SshAuthMethod::KeyFile,
            ssh_password: String::new(),
            ssl_mode: SslMode::Disabled,
            ssl_ca_path: None,
            ssl_client_cert_path: None,
            ssl_client_key_path: None,
            k8s_context: None,
            k8s_namespace: default_k8s_namespace(),
            k8s_kubeconfig_path: None,
            k8s_tunnel_mode: KubernetesTunnelModeKind::PortForward,
            k8s_relay_command: KubernetesRelayCommandKind::Socat,
            k8s_target_kind: KubernetesTargetKind::Pod,
            k8s_target_name: String::new(),
            folder: None,
            folder_id: None,
            order: 0,
            env_color: None,
            read_only: false,
            warehouse: None,
            role: None,
            credentials_path: None,
            billing_project: None,
            billing_cap_gibibytes: default_billing_cap_gibibytes(),
            sasl_mechanism: SaslMechanism::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names are in every saved connection file, so a renamed variant would
    /// lose the reader's connections.
    #[test]
    fn a_driver_is_saved_under_the_same_name_for_good() {
        let names = [
            "MySQL",
            "PostgreSQL",
            "SQLite",
            "ClickHouse",
            "Redis",
            "MongoDB",
            "Cassandra",
            "Aerospike",
            "SqlServer",
            "MariaDb",
            "CockroachDb",
            "Elasticsearch",
            "OpenSearch",
            "Neo4j",
            "Trino",
            "DynamoDb",
            "InfluxDb",
            "Snowflake",
            "BigQuery",
            "TiDb",
            "StarRocks",
            "Doris",
            "SingleStore",
            "TimescaleDb",
            "YugabyteDb",
            "Greenplum",
            "QuestDb",
            "Redshift",
            "Valkey",
            "Kafka",
            "Couchbase",
            "SurrealDb",
            "Etcd",
            "Databricks",
            "SapHana",
            "Oracle",
            "DuckDb",
        ];
        assert_eq!(names.len(), DatabaseDriver::ALL.len());
        for (driver, name) in DatabaseDriver::ALL.into_iter().zip(names) {
            let saved = serde_json::to_string(&driver).expect("a driver is saved");
            assert_eq!(saved, format!("\"{name}\""));
            let loaded: DatabaseDriver = serde_json::from_str(&saved).expect("and loaded");
            assert_eq!(loaded, driver);
        }
    }

    #[test]
    fn a_bare_name_on_sql_server_belongs_to_a_schema_and_not_to_the_database() {
        let mut config = ConnectionConfig {
            database: Some("shop".to_string()),
            ..Default::default()
        };
        assert_eq!(config.starting_database().as_deref(), Some("shop"));
        config.driver = DatabaseDriver::SqlServer;
        assert_eq!(config.starting_database().as_deref(), Some("dbo"));
    }

    #[test]
    fn a_bare_name_belongs_to_the_schema_of_the_user_on_oracle_and_hana() {
        for driver in [DatabaseDriver::Oracle, DatabaseDriver::SapHana] {
            let mut config = ConnectionConfig {
                driver,
                username: "reader".to_string(),
                database: Some("ORCLPDB1".to_string()),
                ..Default::default()
            };
            assert_eq!(config.starting_database().as_deref(), Some("READER"));
            config.username.clear();
            assert_eq!(config.starting_database(), None);
        }
        let mut config = ConnectionConfig {
            driver: DatabaseDriver::DuckDb,
            ..Default::default()
        };
        assert_eq!(config.starting_database().as_deref(), Some("main"));
        for driver in [
            DatabaseDriver::PostgreSQL,
            DatabaseDriver::CockroachDb,
            DatabaseDriver::TimescaleDb,
            DatabaseDriver::YugabyteDb,
            DatabaseDriver::Greenplum,
            DatabaseDriver::QuestDb,
            DatabaseDriver::Redshift,
        ] {
            config.driver = driver;
            assert_eq!(
                config.starting_database().as_deref(),
                Some("public"),
                "{driver}"
            );
        }
    }

    #[test]
    fn every_driver_starts_on_a_port_or_is_a_file() {
        for driver in DatabaseDriver::ALL {
            assert_eq!(
                driver.default_port() == 0,
                driver.is_file_based(),
                "{driver}"
            );
            assert!(
                driver.is_file_based() || !driver.runs_in_memory(),
                "{driver}"
            );
        }
    }

    #[test]
    fn a_connection_saved_before_the_cloud_fields_still_loads() {
        let mut saved =
            serde_json::to_value(ConnectionConfig::default()).expect("a connection is saved");
        let fields = saved.as_object_mut().expect("an object");
        for name in [
            "warehouse",
            "role",
            "credentials_path",
            "billing_project",
            "billing_cap_gibibytes",
            "sasl_mechanism",
        ] {
            assert!(fields.remove(name).is_some(), "{name}");
        }
        let loaded: ConnectionConfig = serde_json::from_value(saved).expect("and loaded");
        assert_eq!(loaded.warehouse, None);
        assert_eq!(loaded.credentials_path, None);
        assert_eq!(loaded.billing_cap_gibibytes, 10);
        assert_eq!(loaded.sasl_mechanism, SaslMechanism::None);
    }

    #[test]
    fn new_drivers_start_on_their_own_port_and_name() {
        for (driver, port, name) in [
            (DatabaseDriver::SqlServer, 1433, "SQL Server"),
            (DatabaseDriver::MariaDb, 3306, "MariaDB"),
            (DatabaseDriver::CockroachDb, 26257, "CockroachDB"),
            (DatabaseDriver::Elasticsearch, 9200, "Elasticsearch"),
            (DatabaseDriver::OpenSearch, 9200, "OpenSearch"),
            (DatabaseDriver::Neo4j, 7474, "Neo4j"),
            (DatabaseDriver::Trino, 8080, "Trino"),
            (DatabaseDriver::DynamoDb, 8000, "DynamoDB"),
            (DatabaseDriver::InfluxDb, 8086, "InfluxDB"),
            (DatabaseDriver::Snowflake, 443, "Snowflake"),
            (DatabaseDriver::BigQuery, 443, "BigQuery"),
            (DatabaseDriver::TiDb, 4000, "TiDB"),
            (DatabaseDriver::StarRocks, 9030, "StarRocks"),
            (DatabaseDriver::Doris, 9030, "Apache Doris"),
            (DatabaseDriver::SingleStore, 3306, "SingleStore"),
            (DatabaseDriver::TimescaleDb, 5432, "TimescaleDB"),
            (DatabaseDriver::YugabyteDb, 5433, "YugabyteDB"),
            (DatabaseDriver::Greenplum, 5432, "Greenplum"),
            (DatabaseDriver::QuestDb, 8812, "QuestDB"),
            (DatabaseDriver::Redshift, 5439, "Amazon Redshift"),
            (DatabaseDriver::Valkey, 6379, "Valkey"),
            (DatabaseDriver::Kafka, 9092, "Apache Kafka"),
            (DatabaseDriver::Couchbase, 8093, "Couchbase"),
            (DatabaseDriver::SurrealDb, 8000, "SurrealDB"),
            (DatabaseDriver::Etcd, 2379, "etcd"),
            (DatabaseDriver::Databricks, 443, "Databricks"),
            (DatabaseDriver::SapHana, 30015, "SAP HANA"),
            (DatabaseDriver::Oracle, 1521, "Oracle"),
            (DatabaseDriver::DuckDb, 0, "DuckDB"),
        ] {
            assert_eq!(driver.default_port(), port);
            assert_eq!(driver.to_string(), name);
        }
    }
}
