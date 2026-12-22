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
