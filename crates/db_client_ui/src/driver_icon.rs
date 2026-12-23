use db_client::DatabaseDriver;
use gpui::{Hsla, StyledImage, img, rgb};
use ui::{Color, Icon, IconName, IconSize, prelude::*};

/// Bundled asset path of the full-color brand logo SVG for a driver.
///
/// Returned as `&'static str` so this can be called from `render` without
/// allocating. The logo is rasterized in full color via `img()`; the monochrome
/// `svg()` icon path would flatten the brand colors into a single tint.
pub(crate) fn brand_icon_path(driver: DatabaseDriver) -> &'static str {
    match driver {
        DatabaseDriver::MySQL => "icons/db_brands/mysql.svg",
        DatabaseDriver::PostgreSQL => "icons/db_brands/postgresql.svg",
        DatabaseDriver::SQLite => "icons/db_brands/sqlite.svg",
        DatabaseDriver::ClickHouse => "icons/db_brands/clickhouse.svg",
        DatabaseDriver::Redis => "icons/db_brands/redis.svg",
        DatabaseDriver::MongoDB => "icons/db_brands/mongodb.svg",
        DatabaseDriver::Cassandra => "icons/db_brands/cassandra.svg",
        DatabaseDriver::Aerospike => "icons/db_brands/aerospike.svg",
        DatabaseDriver::SqlServer => "icons/db_brands/sql_server.svg",
        DatabaseDriver::MariaDb => "icons/db_brands/mariadb.svg",
        DatabaseDriver::CockroachDb => "icons/db_brands/cockroachdb.svg",
        DatabaseDriver::Elasticsearch => "icons/db_brands/elasticsearch.svg",
        DatabaseDriver::OpenSearch => "icons/db_brands/opensearch.svg",
        DatabaseDriver::Neo4j => "icons/db_brands/neo4j.svg",
        DatabaseDriver::Trino => "icons/db_brands/trino.svg",
        DatabaseDriver::DynamoDb => "icons/db_brands/dynamodb.svg",
        DatabaseDriver::InfluxDb => "icons/db_brands/influxdb.svg",
        DatabaseDriver::Snowflake => "icons/db_brands/snowflake.svg",
        DatabaseDriver::BigQuery => "icons/db_brands/bigquery.svg",
        DatabaseDriver::TiDb => "icons/db_brands/tidb.svg",
        DatabaseDriver::StarRocks => "icons/db_brands/starrocks.svg",
        DatabaseDriver::Doris => "icons/db_brands/doris.svg",
        DatabaseDriver::SingleStore => "icons/db_brands/singlestore.svg",
        DatabaseDriver::TimescaleDb => "icons/db_brands/timescaledb.svg",
        DatabaseDriver::YugabyteDb => "icons/db_brands/yugabytedb.svg",
        DatabaseDriver::Greenplum => "icons/db_brands/greenplum.svg",
        DatabaseDriver::QuestDb => "icons/db_brands/questdb.svg",
        DatabaseDriver::Redshift => "icons/db_brands/redshift.svg",
        DatabaseDriver::Valkey => "icons/db_brands/valkey.svg",
        DatabaseDriver::Kafka => "icons/db_brands/kafka.svg",
        DatabaseDriver::Couchbase => "icons/db_brands/couchbase.svg",
        DatabaseDriver::SurrealDb => "icons/db_brands/surrealdb.svg",
        DatabaseDriver::Etcd => "icons/db_brands/etcd.svg",
        DatabaseDriver::Databricks => "icons/db_brands/databricks.svg",
        DatabaseDriver::SapHana => "icons/db_brands/sap_hana.svg",
        DatabaseDriver::Oracle => "icons/db_brands/oracle.svg",
        DatabaseDriver::DuckDb => "icons/db_brands/duckdb.svg",
    }
}

/// Signature brand color of a driver, used only to tint the fallback glyph when
/// the brand logo asset cannot be loaded.
pub(crate) fn brand_color(driver: DatabaseDriver) -> Hsla {
    let hex = match driver {
        DatabaseDriver::MySQL => 0x00618A,
        DatabaseDriver::PostgreSQL => 0x336791,
        DatabaseDriver::SQLite => 0x0B7FCC,
        DatabaseDriver::ClickHouse => 0xF9FF69,
        DatabaseDriver::Redis => 0xD82C20,
        DatabaseDriver::MongoDB => 0x47A248,
        DatabaseDriver::Cassandra => 0x1287B1,
        DatabaseDriver::Aerospike => 0xC22127,
        DatabaseDriver::SqlServer => 0xCC2927,
        DatabaseDriver::MariaDb => 0xC0765A,
        DatabaseDriver::CockroachDb => 0x6933FF,
        DatabaseDriver::Elasticsearch => 0x00BFB3,
        DatabaseDriver::OpenSearch => 0x0085CA,
        DatabaseDriver::Neo4j => 0x018BFF,
        DatabaseDriver::Trino => 0xDD00A1,
        DatabaseDriver::DynamoDb => 0x4053D6,
        DatabaseDriver::InfluxDb => 0x9394FF,
        DatabaseDriver::Snowflake => 0x29B5E8,
        DatabaseDriver::BigQuery => 0x669DF6,
        DatabaseDriver::TiDb => 0xE3303B,
        DatabaseDriver::StarRocks => 0xE8A33D,
        DatabaseDriver::Doris => 0x2B7BE5,
        DatabaseDriver::SingleStore => 0xAA00FF,
        DatabaseDriver::TimescaleDb => 0xD9B400,
        DatabaseDriver::YugabyteDb => 0xFF6E42,
        DatabaseDriver::Greenplum => 0x0B9E6C,
        DatabaseDriver::QuestDb => 0xD14671,
        DatabaseDriver::Redshift => 0x4D72E0,
        DatabaseDriver::Valkey => 0x6983FF,
        DatabaseDriver::Kafka => 0x7A8794,
        DatabaseDriver::Couchbase => 0xEA2328,
        DatabaseDriver::SurrealDb => 0xFF00A0,
        DatabaseDriver::Etcd => 0x419EDA,
        DatabaseDriver::Databricks => 0xFF5F46,
        DatabaseDriver::SapHana => 0x0A84D6,
        DatabaseDriver::Oracle => 0xD2503A,
        DatabaseDriver::DuckDb => 0xD6B600,
    };
    rgb(hex).into()
}

/// Full-color brand logo element for a driver. Falls back to the database glyph
/// tinted with the driver's brand color if the asset cannot be loaded, so the
/// row never shows a blank or broken icon.
pub(crate) fn brand_icon(driver: DatabaseDriver, size: IconSize) -> impl IntoElement {
    let rems = size.rems();
    img(brand_icon_path(driver))
        .size(rems)
        .flex_none()
        .with_fallback(move || {
            Icon::new(IconName::DatabaseZap)
                .size(size)
                .color(Color::Custom(brand_color(driver)))
                .into_any_element()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brand_icon_path_is_unique_and_bundled_per_driver() {
        let mut seen = std::collections::HashSet::new();
        for driver in DatabaseDriver::ALL {
            let path = brand_icon_path(driver);
            assert!(
                path.starts_with("icons/db_brands/") && path.ends_with(".svg"),
                "unexpected asset path for {driver}: {path}"
            );
            assert!(
                seen.insert(path),
                "duplicate asset path for {driver}: {path}"
            );
            let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../assets")
                .join(path);
            assert!(file.is_file(), "no asset for {driver}: {}", file.display());
        }
    }

    #[test]
    fn brand_color_matches_signature_values() {
        let cases = [
            (DatabaseDriver::MySQL, 0x00618A),
            (DatabaseDriver::PostgreSQL, 0x336791),
            (DatabaseDriver::SQLite, 0x0B7FCC),
            (DatabaseDriver::ClickHouse, 0xF9FF69),
            (DatabaseDriver::Redis, 0xD82C20),
            (DatabaseDriver::MongoDB, 0x47A248),
            (DatabaseDriver::Cassandra, 0x1287B1),
            (DatabaseDriver::Aerospike, 0xC22127),
            (DatabaseDriver::SqlServer, 0xCC2927),
            (DatabaseDriver::MariaDb, 0xC0765A),
            (DatabaseDriver::CockroachDb, 0x6933FF),
            (DatabaseDriver::Elasticsearch, 0x00BFB3),
            (DatabaseDriver::OpenSearch, 0x0085CA),
            (DatabaseDriver::Neo4j, 0x018BFF),
            (DatabaseDriver::Trino, 0xDD00A1),
            (DatabaseDriver::DynamoDb, 0x4053D6),
            (DatabaseDriver::InfluxDb, 0x9394FF),
            (DatabaseDriver::Snowflake, 0x29B5E8),
            (DatabaseDriver::BigQuery, 0x669DF6),
            (DatabaseDriver::TiDb, 0xE3303B),
            (DatabaseDriver::StarRocks, 0xE8A33D),
            (DatabaseDriver::Doris, 0x2B7BE5),
            (DatabaseDriver::SingleStore, 0xAA00FF),
            (DatabaseDriver::TimescaleDb, 0xD9B400),
            (DatabaseDriver::YugabyteDb, 0xFF6E42),
            (DatabaseDriver::Greenplum, 0x0B9E6C),
            (DatabaseDriver::QuestDb, 0xD14671),
            (DatabaseDriver::Redshift, 0x4D72E0),
            (DatabaseDriver::Valkey, 0x6983FF),
            (DatabaseDriver::Kafka, 0x7A8794),
            (DatabaseDriver::Couchbase, 0xEA2328),
            (DatabaseDriver::SurrealDb, 0xFF00A0),
            (DatabaseDriver::Etcd, 0x419EDA),
            (DatabaseDriver::Databricks, 0xFF5F46),
            (DatabaseDriver::SapHana, 0x0A84D6),
            (DatabaseDriver::Oracle, 0xD2503A),
            (DatabaseDriver::DuckDb, 0xD6B600),
        ];
        for (driver, hex) in cases {
            assert_eq!(
                brand_color(driver),
                Hsla::from(rgb(hex)),
                "unexpected brand color for {driver}"
            );
        }
    }
}
