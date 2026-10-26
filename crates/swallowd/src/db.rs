use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::str::FromStr;

/// Open the SQLite pool and apply embedded migrations.
///
/// Migrations live in `crates/swallowd/migrations` and are baked into the binary
/// at compile time, so a fresh server needs no separate migration step.
pub async fn connect(database_url: &str) -> anyhow::Result<SqlitePool> {
    let options = SqliteConnectOptions::from_str(database_url)?.foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;

    sqlx::migrate!("./migrations").run(&pool).await?;

    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deleting_app_cascades_build_instances_and_metrics() {
        let pool = connect("sqlite::memory:").await.unwrap();
        let user = crate::models::ensure_default_user(&pool).await.unwrap();
        let app = crate::models::App::create(
            &pool, user, "cascade", "repo", "main", "cascade", None, None,
        )
        .await
        .unwrap();
        let build = crate::models::Build::create(&pool, app.id, "sha")
            .await
            .unwrap();
        let instance =
            sqlx::query("INSERT INTO instances(app_id, build_id, status) VALUES (?, ?, 'running')")
                .bind(app.id)
                .bind(build)
                .execute(&pool)
                .await
                .unwrap()
                .last_insert_rowid();
        crate::models::Metric::record(&pool, instance, 1.0, 100, 200)
            .await
            .unwrap();
        assert!(crate::models::App::delete(&pool, app.id).await.unwrap());
        for table in ["builds", "instances", "metrics"] {
            let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 0, "{table} retained orphan rows");
        }
    }
}
