use crate::gen_csv::PROXY_POOL_GROUP_ANTPOOL;
use crate::schema;
use crate::stats::{
    BlockStats, FeerateStats, InputStats, OutputStats, ScriptStats, Stats, TxStats,
};
use crate::MainError;
use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use diesel::sql_query;
use diesel::sql_types::{BigInt, Float, Integer, Nullable, Text};
use diesel::sqlite::SqliteConnection;
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};
use log::{debug, info};
use std::collections::BTreeSet;
use std::error::Error;

pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!("./migrations/");

pub type MigrationError = Box<dyn Error + Send + Sync>;

#[derive(Debug, QueryableByName)]
pub struct TableInfo {
    #[diesel(sql_type = Text)]
    pub name: String,
}

#[derive(Debug, QueryableByName)]
pub struct AvgAndSum {
    #[diesel(sql_type = Float)]
    pub avg: f32,
    #[diesel(sql_type = BigInt)]
    pub sum: i64,
}

#[derive(Debug, QueryableByName)]
pub struct DateColumn {
    #[diesel(sql_type = Text)]
    pub date: String,
}

#[derive(Debug, QueryableByName)]
pub struct SubsidyAndFees {
    #[diesel(sql_type = Float)]
    pub subsidy_avg: f32,
    #[diesel(sql_type = Float)]
    pub fees_avg: f32,
}

pub fn open_db_and_run_migrations(database_path: &str) -> Result<SqliteConnection, MainError> {
    debug!("trying to open database: {}", database_path);
    let mut conn = SqliteConnection::establish(database_path)?;
    debug!("trying to run pending migrations..");
    conn.run_pending_migrations(MIGRATIONS)?;
    info!("database {} opened", database_path);
    Ok(conn)
}

pub fn performance_tune(conn: &mut SqliteConnection) -> Result<(), diesel::result::Error> {
    debug!("performance tuning the database for batch inserts..");
    // batch_execute(), because a prepared statement only ever runs the first
    // statement of the query and silently drops the rest.
    //
    // There used to be a `pragma temp_store = memory` here. It did nothing for
    // the inserts and made the group-by queries behind the csv files about
    // twice as slow, and those run on this same connection, so it is gone.
    conn.batch_execute(
        r#"
        pragma journal_mode = WAL;
        pragma synchronous = normal;
    "#,
    )?;
    Ok(())
}

pub fn get_db_block_height(
    conn: &mut SqliteConnection,
) -> Result<Option<i64>, diesel::result::Error> {
    schema::block_stats::dsl::block_stats
        .select(diesel::dsl::max(schema::block_stats::height))
        .first(conn)
}

/// Returns block heights that have stats at or above the given version.
///
/// Used to identify blocks that are already up-to-date and should be
/// skipped during re-processing. Blocks NOT in this list need their
/// stats recalculated (or have yet to be processed)
pub fn block_heights_greater_equals_version(
    conn: &mut SqliteConnection,
    min_version: i32,
) -> Result<Vec<i64>, diesel::result::Error> {
    use crate::schema::block_stats::dsl::*;

    block_stats
        .filter(stats_version.ge(min_version))
        .select(height)
        .load::<i64>(conn)
}

pub fn list_column_names(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<Vec<TableInfo>, diesel::result::Error> {
    sql_query(format!("PRAGMA table_info({})", table)).get_results(conn)
}

/// Returns the average and the sum of a column for each date.
///
/// The frontend joins the resulting CSV file with date.csv by row position, so
/// the rows must be in the same order as the ones of [`date_column()`].
pub fn column_sum_and_avg_by_date(
    conn: &mut SqliteConnection,
    colname: &str,
    table: &str,
) -> Result<Vec<AvgAndSum>, diesel::result::Error> {
    sql_query(format!(
        "SELECT avg({}) as avg, sum({}) as sum FROM {} GROUP BY date ORDER BY date",
        colname, colname, table
    ))
    .get_results(conn)
}

/// Returns the average coinbase subsidy and the average coinbase fees for each
/// date, in the same order as [`date_column()`].
pub fn coinbase_subsidy_and_fees_avg_by_date(
    conn: &mut SqliteConnection,
) -> Result<Vec<SubsidyAndFees>, diesel::result::Error> {
    sql_query(
        "SELECT \
         avg(5000000000 >> (height / 210000)) as subsidy_avg, \
         avg(coinbase_output_amount - (5000000000 >> (height / 210000))) as fees_avg \
         FROM block_stats GROUP BY date ORDER BY date",
    )
    .get_results(conn)
}

/// Returns every date that has at least one block, sorted ascending. This is
/// the date column the metric CSV files are joined with by row position.
pub fn date_column(conn: &mut SqliteConnection) -> Result<Vec<DateColumn>, diesel::result::Error> {
    sql_query("SELECT date as date FROM block_stats GROUP BY date ORDER BY date".to_string())
        .get_results(conn)
}

#[derive(Debug, QueryableByName)]
pub struct MiningPoolID {
    #[diesel(sql_type = Integer)]
    pub pool_id: i32,
    #[diesel(sql_type = Integer)]
    pub count: i32,
}

pub fn current_top_mining_pools(
    conn: &mut SqliteConnection,
) -> Result<Vec<MiningPoolID>, diesel::result::Error> {
    sql_query(
        r#"
        WITH recent_blocks AS (
            SELECT pool_id
            FROM block_stats
            ORDER BY height DESC
            LIMIT 2016*2
        )
        SELECT pool_id, COUNT(*) as count
        FROM recent_blocks
        GROUP BY pool_id
        HAVING COUNT(*) > 0
        ORDER BY count DESC;
        "#
        .to_string(),
    )
    .get_results(conn)
}

#[derive(Debug, QueryableByName)]
pub struct Top5PoolBlocksPerDay {
    #[diesel(sql_type = Text)]
    pub date: String,
    #[diesel(sql_type = Integer)]
    pub top1_blocks: i32,
    #[diesel(sql_type = Integer)]
    pub top2_blocks: i32,
    #[diesel(sql_type = Integer)]
    pub top3_blocks: i32,
    #[diesel(sql_type = Integer)]
    pub top4_blocks: i32,
    #[diesel(sql_type = Integer)]
    pub top5_blocks: i32,
    #[diesel(sql_type = Integer)]
    pub total: i32,
}

// formats a vector of i32's to comma separated list of ids
// suitable for SQL
// vec![1, 2, 3] -> "1, 2, 3"
fn vec_to_string(ids: &[i32]) -> String {
    ids.iter()
        .map(|&num| num.to_string())
        .collect::<Vec<String>>()
        .join(", ")
}

/// Gets the blocks per day for the top 5 pool groups.
/// A pool group can either be single pool or a group of pools
/// like e.g. a proxy pool group.
pub fn blocks_per_day_top5_pool_groups(
    conn: &mut SqliteConnection,
    pool_groups: &[Vec<i32>; 5],
) -> Result<Vec<Top5PoolBlocksPerDay>, diesel::result::Error> {
    let mut all_ids = BTreeSet::new();
    for group in pool_groups.iter() {
        for id in group.iter() {
            all_ids.insert(*id);
        }
    }

    sql_query(format!(
        r#"
        SELECT * FROM (
            SELECT
                t."date",
                COUNT(CASE WHEN pool_id IN ({}) THEN 1 END) AS top1_blocks,
                COUNT(CASE WHEN pool_id IN ({}) then 1 END) AS top2_blocks,
                COUNT(CASE WHEN pool_id IN ({}) THEN 1 END) AS top3_blocks,
                COUNT(CASE WHEN pool_id IN ({}) THEN 1 END) AS top4_blocks,
                COUNT(CASE WHEN pool_id IN ({}) THEN 1 END) AS top5_blocks,
                COALESCE(subquery.total_count, 0) AS total
            FROM block_stats t
            LEFT JOIN (
                SELECT "date", COUNT(*) AS total_count
                FROM block_stats
                GROUP BY "date"
            ) subquery
                ON t."date" = subquery."date"
            WHERE pool_id IN ({})
            GROUP BY t."date", subquery.total_count
            ORDER BY t."date" DESC
            -- keep the most recent 2190 days (about six years) that have a top-5 block
            LIMIT (365 * 6)
        ) X
        ORDER BY "date" ASC;
        "#,
        // ids for CASE WHEN pool_id
        vec_to_string(&pool_groups[0]),
        vec_to_string(&pool_groups[1]),
        vec_to_string(&pool_groups[2]),
        vec_to_string(&pool_groups[3]),
        vec_to_string(&pool_groups[4]),
        // ids for WHERE pool_id IN
        vec_to_string(&all_ids.iter().copied().collect::<Vec<i32>>()),
    ))
    .get_results(conn)
}

#[derive(Debug, QueryableByName)]
pub struct CentralizationIndex {
    #[diesel(sql_type = Text)]
    pub date: String,
    #[diesel(sql_type = Integer)]
    pub top1_count: i32,
    #[diesel(sql_type = Integer)]
    pub top2_count: i32,
    #[diesel(sql_type = Integer)]
    pub top3_count: i32,
    #[diesel(sql_type = Integer)]
    pub top4_count: i32,
    #[diesel(sql_type = Integer)]
    pub top5_count: i32,
    #[diesel(sql_type = Integer)]
    pub top6_count: i32,
    #[diesel(sql_type = Integer)]
    pub total_blocks: i32,
}

pub fn mining_centralization_index(
    conn: &mut SqliteConnection,
) -> Result<Vec<CentralizationIndex>, diesel::result::Error> {
    sql_query(
        r#"
        WITH RankedPoolCounts AS (
            SELECT
                date,
                pool_id,
                COUNT(*) AS pool_count,
                ROW_NUMBER() OVER (PARTITION BY date ORDER BY COUNT(*) DESC) AS rank
            FROM block_stats
            GROUP BY date, pool_id
        ),
        TotalBlocks AS (
            SELECT
            date,
            COUNT(*) AS total_blocks
            FROM block_stats
            GROUP BY date
        )
        SELECT
            r.date,
            SUM(CASE WHEN r.rank = 1 THEN r.pool_count ELSE 0 END) AS top1_count,
            SUM(CASE WHEN r.rank = 2 THEN r.pool_count ELSE 0 END) AS top2_count,
            SUM(CASE WHEN r.rank = 3 THEN r.pool_count ELSE 0 END) AS top3_count,
            SUM(CASE WHEN r.rank = 4 THEN r.pool_count ELSE 0 END) AS top4_count,
            SUM(CASE WHEN r.rank = 5 THEN r.pool_count ELSE 0 END) AS top5_count,
            SUM(CASE WHEN r.rank = 6 THEN r.pool_count ELSE 0 END) AS top6_count,
            t.total_blocks
        FROM RankedPoolCounts r
        JOIN TotalBlocks t ON r.date = t.date
        WHERE rank <= 6
        GROUP BY r.date, t.total_blocks
        ORDER BY r.date;
        "#,
    )
    .get_results(conn)
}

pub fn mining_centralization_index_with_proxy_pools(
    conn: &mut SqliteConnection,
) -> Result<Vec<CentralizationIndex>, diesel::result::Error> {
    sql_query(format!(
        r#"
        WITH RankedPoolCounts AS (
            SELECT
                date,
                CASE
                    WHEN pool_id IN ({}) THEN 9999  -- group "AntPool & friends" into pool 9999
                    ELSE pool_id  -- Keep other pools as they are
                END AS pool_group,
                COUNT(*) AS pool_count,
                ROW_NUMBER() OVER (PARTITION BY date ORDER BY COUNT(*) DESC) AS rank
            FROM block_stats
            GROUP BY date, pool_group
        ),
        TotalBlocks AS (
            SELECT
            date,
            COUNT(*) AS total_blocks
            FROM block_stats
            GROUP BY date
        )
        SELECT
            r.date,
            SUM(CASE WHEN r.rank = 1 THEN r.pool_count ELSE 0 END) AS top1_count,
            SUM(CASE WHEN r.rank = 2 THEN r.pool_count ELSE 0 END) AS top2_count,
            SUM(CASE WHEN r.rank = 3 THEN r.pool_count ELSE 0 END) AS top3_count,
            SUM(CASE WHEN r.rank = 4 THEN r.pool_count ELSE 0 END) AS top4_count,
            SUM(CASE WHEN r.rank = 5 THEN r.pool_count ELSE 0 END) AS top5_count,
            SUM(CASE WHEN r.rank = 6 THEN r.pool_count ELSE 0 END) AS top6_count,
            t.total_blocks
        FROM RankedPoolCounts r
        JOIN TotalBlocks t ON r.date = t.date
        WHERE rank <= 6
        GROUP BY r.date, t.total_blocks
        ORDER BY r.date;
        "#,
        vec_to_string(
            &(PROXY_POOL_GROUP_ANTPOOL
                .iter()
                .map(|i| *i as i32)
                .collect::<Vec<i32>>())
        ),
    ))
    .get_results(conn)
}

#[derive(QueryableByName)]
pub struct PoolsMiningEphemeralDust {
    #[diesel(sql_type = BigInt)]
    pub pool_id: i64,
    #[diesel(sql_type = BigInt)]
    pub count: i64,
    #[diesel(sql_type = BigInt)]
    pub first_ephemeral_dust_height: i64,
    #[diesel(sql_type = Text)]
    pub first_ephemeral_dust_date: String,
}

/// Returns, per pool, the number of blocks that contain at least one
/// transaction spending ephemeral dust, together with the first such block.
/// The count is a number of blocks, not a number of transactions, so that it
/// matches the first block columns next to it.
pub fn get_pools_mining_ephemeral_dust(
    conn: &mut SqliteConnection,
) -> Result<Vec<PoolsMiningEphemeralDust>, diesel::result::Error> {
    sql_query(
    r#"
        SELECT
            t.pool_id,
            COUNT(*) as count,
            MIN(CASE WHEN t.tx_spending_ephemeral_dust > 0 THEN t.height END) AS first_ephemeral_dust_height,
            MIN(CASE WHEN t.tx_spending_ephemeral_dust > 0 THEN t.date END) AS first_ephemeral_dust_date
        FROM (
            SELECT
                bs.date,
                bs.height,
                ts.tx_spending_ephemeral_dust,
                bs.pool_id
            FROM tx_stats ts
            JOIN block_stats bs ON ts.height = bs.height
            WHERE ts.tx_spending_ephemeral_dust > 0
        ) t
        GROUP BY t.pool_id
        ORDER BY first_ephemeral_dust_date;
    "#,
    )
    .get_results(conn)
}

#[derive(QueryableByName)]
pub struct PoolsMiningBIP54Coinbase {
    #[diesel(sql_type = BigInt)]
    pub pool_id: i64,
    #[diesel(sql_type = BigInt)]
    pub count: i64,
    #[diesel(sql_type = BigInt)]
    pub first_bip54_coinbase_height: i64,
    #[diesel(sql_type = Text)]
    pub first_bip54_coinbase_date: String,
}

pub fn get_pools_mining_bip54_coinbase(
    conn: &mut SqliteConnection,
) -> Result<Vec<PoolsMiningBIP54Coinbase>, diesel::result::Error> {
    sql_query(
    r#"
        SELECT
            t.pool_id,
            COUNT(*) as count,
            MIN(CASE WHEN t.coinbase_locktime_set_bip54 > 0 THEN t.height END) AS first_bip54_coinbase_height,
            MIN(CASE WHEN t.coinbase_locktime_set_bip54 > 0 THEN t.date END) AS first_bip54_coinbase_date
        FROM (
            SELECT
                bs.date,
                bs.height,
                bs.coinbase_locktime_set_bip54,
                bs.pool_id
            FROM block_stats bs
            WHERE bs.coinbase_locktime_set_bip54 > 0
        ) t
        GROUP BY t.pool_id
        ORDER BY first_bip54_coinbase_date;
    "#,
    )
    .get_results(conn)
}

#[derive(QueryableByName)]
pub struct PoolsMiningP2A {
    #[diesel(sql_type = BigInt)]
    pub pool_id: i64,
    #[diesel(sql_type = Nullable<BigInt>)]
    pub first_p2a_input_height: Option<i64>,
    #[diesel(sql_type = Nullable<Text>)]
    pub first_p2a_input_date: Option<String>,
    #[diesel(sql_type = Nullable<BigInt>)]
    pub first_p2a_output_height: Option<i64>,
    #[diesel(sql_type = Nullable<Text>)]
    pub first_p2a_output_date: Option<String>,
    #[diesel(sql_type = BigInt)]
    pub total_inputs: i64,
    #[diesel(sql_type = BigInt)]
    pub total_outputs: i64,
}

pub fn get_pools_mining_p2a(
    conn: &mut SqliteConnection,
) -> Result<Vec<PoolsMiningP2A>, diesel::result::Error> {
    sql_query(
        r#"
    SELECT
        t.pool_id,
        MIN(CASE WHEN t.inputs_p2a > 0 THEN t.height END) AS first_p2a_input_height,
        MIN(CASE WHEN t.inputs_p2a > 0 THEN t.date END) AS first_p2a_input_date,
        MIN(CASE WHEN t.outputs_p2a > 0 THEN t.height END) AS first_p2a_output_height,
        MIN(CASE WHEN t.outputs_p2a > 0 THEN t.date END) AS first_p2a_output_date,
        SUM(t.inputs_p2a)  AS total_inputs,
        SUM(t.outputs_p2a) AS total_outputs
    FROM (
        SELECT
            bs.date,
            bs.height,
            is2.inputs_p2a,
            os.outputs_p2a,
            bs.pool_id
        FROM input_stats  is2
        JOIN block_stats  bs ON is2.height = bs.height
        JOIN output_stats os ON is2.height = os.height
        WHERE is2.inputs_p2a > 0 OR os.outputs_p2a > 0
    ) t
    GROUP BY t.pool_id
    ORDER BY first_p2a_input_date NULLS LAST;
    "#,
    )
    .get_results(conn)
}

#[derive(QueryableByName)]
pub struct PoolBlockPerDay {
    #[diesel(sql_type = Text)]
    pub date: String,
    #[diesel(sql_type = BigInt)]
    pub count: i64,
    #[diesel(sql_type = BigInt)]
    pub total: i64,
}

/// Returns per-pool stats for blocks where a specific version bit is set:
/// pool_id, total block count, height and date of the first such block.
/// Only blocks within [start_height, end_height] are considered.
pub fn get_pools_mining_version_bit(
    conn: &mut SqliteConnection,
    bit: u8,
    start_height: i64,
    end_height: i64,
) -> Result<Vec<(i64, i64, i64, String)>, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        pool_id: i64,
        #[diesel(sql_type = BigInt)]
        count: i64,
        #[diesel(sql_type = BigInt)]
        first_height: i64,
        #[diesel(sql_type = Text)]
        first_date: String,
    }

    let bit_mask: u32 = 1 << bit;
    let rows: Vec<Row> = sql_query(format!(
        r#"
        SELECT
            pool_id,
            COUNT(*) AS count,
            MIN(height) AS first_height,
            MIN(date) AS first_date
        FROM block_stats
        WHERE (version & {bit_mask}) != 0
          AND height >= {start_height}
          AND height <= {end_height}
        GROUP BY pool_id
        ORDER BY first_date;
        "#,
    ))
    .get_results(conn)?;
    Ok(rows
        .into_iter()
        .map(|r| (r.pool_id, r.count, r.first_height, r.first_date))
        .collect())
}

/// Returns the number of blocks per day where a specific version bit is set.
/// The block version is a u32 in the Bitcoin protocol but stored as a signed
/// integer in SQLite. Using `!= 0` against a single-bit mask avoids any
/// signed/unsigned ambiguity since the bit mask is always a small positive value.
pub fn blocks_signaling_version_bit_per_day(
    conn: &mut SqliteConnection,
    bit: u8,
) -> Result<Vec<i64>, diesel::result::Error> {
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = BigInt)]
        signaling_count: i64,
    }

    let bit_mask: u32 = 1 << bit;
    let rows: Vec<Row> = sql_query(format!(
        r#"
        SELECT
            SUM(CASE WHEN (version & {bit_mask}) != 0 THEN 1 ELSE 0 END) AS signaling_count
        FROM block_stats
        GROUP BY date
        ORDER BY date;
        "#,
    ))
    .get_results(conn)?;
    Ok(rows.into_iter().map(|r| r.signaling_count).collect())
}

pub fn get_blocks_per_day_per_pool(
    conn: &mut SqliteConnection,
    id: i32,
) -> Result<Vec<PoolBlockPerDay>, diesel::result::Error> {
    sql_query(format!(
        r#"
        SELECT
            b.date,
            count(*) AS count,
            t.total
        FROM
            block_stats b
        JOIN (
            SELECT
                date,
                count(*) AS total
            FROM
                block_stats
            GROUP BY
                date
        ) t ON b.date = t.date
        WHERE
            b."pool_id" = {}
        GROUP BY
            b.date, t.total
        ORDER BY
            b.date;
        "#,
        id
    ))
    .get_results(conn)
}

#[derive(Debug, QueryableByName)]
pub struct BlockWithUnclaimedCoinbase {
    #[diesel(sql_type = BigInt)]
    pub height: i64,
    #[diesel(sql_type = Text)]
    pub date: String,
    #[diesel(sql_type = BigInt)]
    pub coinbase_unclaimed_sat: i64,
    #[diesel(sql_type = Integer)]
    pub pool_id: i32,
}

/// Returns all blocks where the miner did not claim the full allowed coinbase reward,
/// ordered by height.
pub fn get_blocks_with_unclaimed_coinbase(
    conn: &mut SqliteConnection,
) -> Result<Vec<BlockWithUnclaimedCoinbase>, diesel::result::Error> {
    sql_query(
        r#"
        SELECT height, date, coinbase_unclaimed_sat, pool_id
        FROM block_stats
        WHERE coinbase_unclaimed_sat > 0
        ORDER BY height
        "#,
    )
    .get_results(conn)
}

pub fn insert_stats(
    conn: &mut SqliteConnection,
    stats: &[Stats],
) -> Result<(), diesel::result::Error> {
    // One transaction for all six tables. The sync resumes from the heights
    // in block_stats, so a block_stats row must never be stored without its
    // rows in the other tables.
    conn.transaction(|conn| {
        insert_block_stats(conn, &stats.iter().map(|s| s.block.clone()).collect())?;
        insert_tx_stats(conn, &stats.iter().map(|s| s.tx.clone()).collect())?;
        insert_input_stats(conn, &stats.iter().map(|s| s.input.clone()).collect())?;
        insert_output_stats(conn, &stats.iter().map(|s| s.output.clone()).collect())?;
        insert_script_stats(conn, &stats.iter().map(|s| s.script.clone()).collect())?;
        insert_feerate_stats(conn, &stats.iter().map(|s| s.feerate.clone()).collect())?;
        Ok(())
    })
}

fn insert_block_stats(
    conn: &mut SqliteConnection,
    stats: &Vec<BlockStats>,
) -> Result<(), diesel::result::Error> {
    use crate::schema::block_stats;
    debug!("Inserting a batch of {} block stats", stats.len());

    diesel::replace_into(block_stats::table)
        .values(stats)
        .execute(conn)?;
    Ok(())
}

fn insert_tx_stats(
    conn: &mut SqliteConnection,
    stats: &Vec<TxStats>,
) -> Result<(), diesel::result::Error> {
    use crate::schema::tx_stats;
    debug!("Inserting a batch of {} tx stats", stats.len());

    diesel::replace_into(tx_stats::table)
        .values(stats)
        .execute(conn)?;
    Ok(())
}

fn insert_input_stats(
    conn: &mut SqliteConnection,
    stats: &Vec<InputStats>,
) -> Result<(), diesel::result::Error> {
    use crate::schema::input_stats;
    debug!("Inserting a batch of {} input stats", stats.len());

    diesel::replace_into(input_stats::table)
        .values(stats)
        .execute(conn)?;
    Ok(())
}

fn insert_output_stats(
    conn: &mut SqliteConnection,
    stats: &Vec<OutputStats>,
) -> Result<(), diesel::result::Error> {
    use crate::schema::output_stats;
    debug!("Inserting a batch of {} output stats", stats.len());

    diesel::replace_into(output_stats::table)
        .values(stats)
        .execute(conn)?;
    Ok(())
}

fn insert_script_stats(
    conn: &mut SqliteConnection,
    stats: &Vec<ScriptStats>,
) -> Result<(), diesel::result::Error> {
    use crate::schema::script_stats;
    debug!("Inserting a batch of {} script stats", stats.len());

    diesel::replace_into(script_stats::table)
        .values(stats)
        .execute(conn)?;
    Ok(())
}

fn insert_feerate_stats(
    conn: &mut SqliteConnection,
    stats: &Vec<FeerateStats>,
) -> Result<(), diesel::result::Error> {
    use crate::schema::feerate_stats;
    debug!("Inserting a batch of {} feerate stats", stats.len());

    diesel::replace_into(feerate_stats::table)
        .values(stats)
        .execute(conn)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rest::Block;
    use serde::Deserialize;
    use std::fs::File;
    use std::io::BufReader;

    fn fixture_stats() -> Stats {
        let buffer = BufReader::new(File::open("./testdata/361582.json").unwrap());
        let mut de = serde_json::Deserializer::from_reader(buffer);
        let block = Block::deserialize(&mut de).expect("test block json to be valid");
        Stats::from_block(block).expect("test block should produce stats")
    }

    #[test]
    fn migrations_can_be_reverted_and_run_again() {
        let mut conn = SqliteConnection::establish(":memory:").unwrap();
        conn.run_pending_migrations(MIGRATIONS).unwrap();
        assert!(!conn.has_pending_migration(MIGRATIONS).unwrap());

        // Runs every down.sql.
        conn.revert_all_migrations(MIGRATIONS).unwrap();
        assert!(conn.has_pending_migration(MIGRATIONS).unwrap());

        conn.run_pending_migrations(MIGRATIONS).unwrap();
        assert!(!conn.has_pending_migration(MIGRATIONS).unwrap());
        assert_eq!(get_db_block_height(&mut conn).unwrap(), None);
    }

    #[test]
    fn a_stats_row_round_trips_through_all_six_tables() {
        // Catches drift between the migrations, schema.rs and the stats
        // structs: every column has to exist with a matching type.
        let mut conn = open_db_and_run_migrations(":memory:").unwrap();
        let stats = fixture_stats();
        insert_stats(&mut conn, std::slice::from_ref(&stats)).unwrap();

        let block: BlockStats = schema::block_stats::table
            .select(BlockStats::as_select())
            .first(&mut conn)
            .unwrap();
        assert_eq!(block, stats.block);

        let tx: TxStats = schema::tx_stats::table
            .select(TxStats::as_select())
            .first(&mut conn)
            .unwrap();
        assert_eq!(tx, stats.tx);

        let input: InputStats = schema::input_stats::table
            .select(InputStats::as_select())
            .first(&mut conn)
            .unwrap();
        assert_eq!(input, stats.input);

        let output: OutputStats = schema::output_stats::table
            .select(OutputStats::as_select())
            .first(&mut conn)
            .unwrap();
        assert_eq!(output, stats.output);

        let script: ScriptStats = schema::script_stats::table
            .select(ScriptStats::as_select())
            .first(&mut conn)
            .unwrap();
        assert_eq!(script, stats.script);

        let feerate: FeerateStats = schema::feerate_stats::table
            .select(FeerateStats::as_select())
            .first(&mut conn)
            .unwrap();
        assert_eq!(feerate, stats.feerate);
    }

    #[test]
    fn a_failed_insert_leaves_no_block_stats_row_behind() {
        // The sync resumes from the heights in block_stats, so a block_stats
        // row without its rows in the other tables would never be filled in.
        let mut conn = open_db_and_run_migrations(":memory:").unwrap();
        // feerate_stats is written last, so this makes the last insert fail.
        sql_query("DROP TABLE feerate_stats")
            .execute(&mut conn)
            .unwrap();

        let result = insert_stats(&mut conn, std::slice::from_ref(&fixture_stats()));

        assert!(result.is_err());
        assert_eq!(get_db_block_height(&mut conn).unwrap(), None);
        assert!(block_heights_greater_equals_version(&mut conn, 0)
            .unwrap()
            .is_empty());
    }

    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(QueryableByName)]
    struct JournalMode {
        #[diesel(sql_type = Text)]
        journal_mode: String,
    }

    #[derive(QueryableByName)]
    struct Synchronous {
        #[diesel(sql_type = Integer)]
        synchronous: i32,
    }

    #[derive(QueryableByName)]
    struct TempStore {
        #[diesel(sql_type = Integer)]
        temp_store: i32,
    }

    fn journal_mode(conn: &mut SqliteConnection) -> String {
        sql_query("PRAGMA journal_mode")
            .get_result::<JournalMode>(conn)
            .unwrap()
            .journal_mode
    }

    fn synchronous(conn: &mut SqliteConnection) -> i32 {
        sql_query("PRAGMA synchronous")
            .get_result::<Synchronous>(conn)
            .unwrap()
            .synchronous
    }

    fn temp_store(conn: &mut SqliteConnection) -> i32 {
        sql_query("PRAGMA temp_store")
            .get_result::<TempStore>(conn)
            .unwrap()
            .temp_store
    }

    #[test]
    fn performance_tune_sets_the_journal_mode_and_the_sync_mode() {
        // A database that lives in a file, because an in-memory database can
        // never be in WAL mode.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mainnet-observer-pragmas-{}-{}.sqlite",
            std::process::id(),
            nanos
        ));
        let path = path.to_string_lossy().to_string();

        // Removes the database files also when an assertion fails. Declared
        // before the connection, so the connection is closed first.
        struct RemoveDb(String);
        impl Drop for RemoveDb {
            fn drop(&mut self) {
                for suffix in ["", "-wal", "-shm"] {
                    let _ = fs::remove_file(format!("{}{}", self.0, suffix));
                }
            }
        }
        let _cleanup = RemoveDb(path.clone());
        let mut conn = open_db_and_run_migrations(&path).expect("the database should open");

        // Start from synchronous = full explicitly, so the test does not
        // depend on the default the system SQLite was built with.
        conn.batch_execute("pragma synchronous = full;").unwrap();

        assert_eq!(journal_mode(&mut conn), "delete");
        assert_eq!(synchronous(&mut conn), 2, "synchronous = full");
        assert_eq!(temp_store(&mut conn), 0, "temp_store = default");

        performance_tune(&mut conn).unwrap();

        assert_eq!(journal_mode(&mut conn), "wal");
        assert_eq!(synchronous(&mut conn), 1, "synchronous = normal");
        // Left alone on purpose: a memory temp store makes the csv queries
        // slower and does nothing for the inserts.
        assert_eq!(temp_store(&mut conn), 0, "temp_store = default");
    }
}
