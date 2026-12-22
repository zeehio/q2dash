//! SQLite dialect compatibility shim.
//!
//! ggsql's default `sql_quantile` (used by boxplot/violin/density stats) emits
//! `FLOOR(...)`/`CEIL(...)`. The bundled SQLite used by ggsql is built without
//! the optional math functions, so those queries fail with
//! `no such function: FLOOR`. This wrapper delegates every SQLite dialect
//! method to ggsql's `SqliteDialect` and only expresses floor/ceil (and the
//! quantile built from them) with SQLite's always-available `CAST(... AS
//! INTEGER)` arithmetic.

use ggsql::plot::CastTargetType;
use ggsql::reader::dialects::SqliteDialect;
use ggsql::reader::{DialectRef, SqlDialect, TypeNames};
use ggsql::sql::{FromItem, Select};

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SqliteCompatDialect;

static SQLITE_COMPAT: SqliteCompatDialect = SqliteCompatDialect;

pub(crate) fn dialect_ref() -> DialectRef {
    &SQLITE_COMPAT
}

fn sqlite_floor(expr: &str) -> String {
    format!(
        "(CAST({expr} AS INTEGER) - CASE WHEN ({expr}) < CAST({expr} AS INTEGER) THEN 1 ELSE 0 END)"
    )
}

impl SqlDialect for SqliteCompatDialect {
    fn sql_like(&self, expr: &str, pattern: &str, case_sensitive: bool) -> String {
        SqliteDialect.sql_like(expr, pattern, case_sensitive)
    }

    fn type_names(&self) -> TypeNames {
        SqliteDialect.type_names()
    }

    fn sql_greatest(&self, exprs: &[&str]) -> String {
        SqliteDialect.sql_greatest(exprs)
    }

    fn sql_least(&self, exprs: &[&str]) -> String {
        SqliteDialect.sql_least(exprs)
    }

    fn supports_spatial(&self) -> bool {
        SqliteDialect.supports_spatial()
    }

    fn sql_date_literal(&self, days_since_epoch: i32) -> String {
        SqliteDialect.sql_date_literal(days_since_epoch)
    }

    fn sql_temporal_as_number(&self, expr: &str, kind: CastTargetType) -> String {
        SqliteDialect.sql_temporal_as_number(expr, kind)
    }

    fn sql_number_as_temporal(&self, expr: &str, kind: CastTargetType) -> String {
        SqliteDialect.sql_number_as_temporal(expr, kind)
    }

    fn sql_datetime_literal(&self, microseconds_since_epoch: i64) -> String {
        SqliteDialect.sql_datetime_literal(microseconds_since_epoch)
    }

    fn sql_time_literal(&self, nanoseconds_since_midnight: i64) -> String {
        SqliteDialect.sql_time_literal(nanoseconds_since_midnight)
    }

    fn sql_boolean_literal(&self, value: bool) -> String {
        SqliteDialect.sql_boolean_literal(value)
    }

    fn sql_spatial_setup(&self) -> Vec<String> {
        SqliteDialect.sql_spatial_setup()
    }

    fn sql_st_transform(&self, column: &str, source_crs: &str, target_crs: &str) -> String {
        SqliteDialect.sql_st_transform(column, source_crs, target_crs)
    }

    fn sql_make_envelope(&self, xmin: f64, ymin: f64, xmax: f64, ymax: f64) -> String {
        SqliteDialect.sql_make_envelope(xmin, ymin, xmax, ymax)
    }

    fn sql_ensure_geometry(&self, column: &str) -> String {
        SqliteDialect.sql_ensure_geometry(column)
    }

    fn sql_geometry_bbox(&self, column: &str, from: &str) -> String {
        SqliteDialect.sql_geometry_bbox(column, from)
    }

    fn sql_aggregate(&self, name: &str, qcol: &str) -> Option<String> {
        SqliteDialect.sql_aggregate(name, qcol)
    }

    /// Ceiling without `CEIL`: SQLite's `CAST` truncates toward zero.
    fn sql_ceil(&self, expr: &str) -> String {
        format!(
            "(CAST({expr} AS INTEGER) + CASE WHEN ({expr}) > CAST({expr} AS INTEGER) THEN 1 ELSE 0 END)"
        )
    }

    /// `percentile_cont` interpolation using the floor/ceil expressions above.
    fn sql_quantile(
        &self,
        column: &str,
        fraction: f64,
        from: FromItem<'_>,
        groups: &[String],
    ) -> String {
        let qt = self.quote_ident("__ggsql_qt__");
        let tile = self.quote_ident("__ggsql_tile__");
        let quoted_column = self.quote_ident(column);
        let x = format!("{fraction} * (cnt - 1)");
        let floor_x = sqlite_floor(&x);
        let lo = format!("1 + {floor_x}");
        let hi = format!("1 + {}", self.sql_ceil(&x));
        let frac = format!("{x} - {floor_x}");
        let (partition_by, group_cols, group_filter) = if groups.is_empty() {
            (String::new(), String::new(), None)
        } else {
            let quoted: Vec<String> = groups.iter().map(|g| self.quote_ident(g)).collect();
            let filter = quoted
                .iter()
                .map(|q| self.sql_null_safe_eq(&format!("{tile}.{q}"), &format!("{qt}.{q}")))
                .collect::<Vec<_>>()
                .join(" AND ");
            (
                format!("PARTITION BY {} ", quoted.join(", ")),
                format!(", {}", quoted.join(", ")),
                Some(filter),
            )
        };
        let inner = Select::new(self)
            .select(format!(
                "{quoted_column} AS __val, \
                 ROW_NUMBER() OVER ({partition_by}ORDER BY {quoted_column}) AS rn, \
                 COUNT(*) OVER ({partition_by}) AS cnt{group_cols}"
            ))
            .from_aliased(from, "__ggsql_pct__")
            .and_where(format!("{quoted_column} IS NOT NULL"))
            .build();
        let mut outer = Select::new(self)
            .select(format!(
                "MAX(CASE WHEN rn = {lo} THEN __val END) + \
                 (MAX(CASE WHEN rn = {hi} THEN __val END) - \
                  MAX(CASE WHEN rn = {lo} THEN __val END)) * MAX({frac})"
            ))
            .from_aliased(FromItem::Query(&inner), "__ggsql_tile__");
        if let Some(filter) = group_filter {
            outer = outer.and_where(filter);
        }
        format!("({})", outer.build())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ceil_and_quantile_avoid_math_functions() {
        let dialect = SqliteCompatDialect;
        let ceil = dialect.sql_ceil("x");
        assert!(!ceil.contains("CEIL("), "{ceil}");
        let quantile = dialect.sql_quantile(
            "val",
            0.25,
            FromItem::Fragment("\"t\""),
            &["grp".to_string()],
        );
        assert!(!quantile.contains("FLOOR("), "{quantile}");
        assert!(!quantile.contains("CEIL("), "{quantile}");
        assert!(quantile.contains("CAST("), "{quantile}");
        assert!(quantile.contains("ROW_NUMBER()"), "{quantile}");
    }
}
