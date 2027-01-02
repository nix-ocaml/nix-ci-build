//! A content-addressed dictionary is shared across runs. Only reverse edges
//! and search fields stay in memory. Fetch forward edges from verified blocks.
use super::*;
use anyhow::ensure;
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, Semaphore};

const MIB: usize = 1 << 20;
const MAX_ROWS: usize = 65_536;
const MAX_EDGES: usize = 524_288;
const MAX_INDEX: usize = 16 * MIB;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Identity {
    pub set: String,
    pub attr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(super) struct Row {
    pub drv_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default)]
    pub attributes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<Identity>,
    pub block: Option<usize>,
    pub offset: usize,
    #[serde(default)]
    pub input_count: usize,
    pub reverse: Vec<usize>,
}

#[derive(Default)]
pub(super) struct Catalog {
    pub rows: Vec<Row>,
    pub roots: usize,
    pub by_path: HashMap<String, usize>,
}

impl Catalog {
    fn new(rows: Vec<Row>, roots: Option<usize>) -> Self {
        let roots =
            roots.unwrap_or_else(|| rows.iter().filter(|row| !row.attributes.is_empty()).count());
        let by_path = rows
            .iter()
            .enumerate()
            .map(|(i, r)| (r.drv_path.clone(), i))
            .collect();
        Self {
            rows,
            roots,
            by_path,
        }
    }

    pub fn get(&self, path: &str) -> Option<&Row> {
        self.by_path.get(path).map(|&i| &self.rows[i])
    }
}

// Read only the fields needed by the search index. In particular, don't
// build a JSON object tree for every output and input selection in the graph.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Definition {
    drv_path: String,
    name: Option<String>,
    system: Option<String>,
    #[serde(default)]
    attributes: Vec<String>,
    #[serde(default)]
    identities: Vec<Identity>,
    #[serde(default)]
    dependencies: Vec<String>,
}

#[derive(Default)]
struct Builder {
    rows: Vec<Row>,
    seen: HashSet<String>,
    parents: HashMap<String, Vec<usize>>,
    bytes: usize,
    edges: usize,
}

impl Builder {
    fn add(&mut self, defs: &[Value], block: Option<usize>, bytes: usize) -> Result<()> {
        self.index(
            defs.iter()
                .map(Definition::deserialize)
                .collect::<serde_json::Result<_>>()?,
            block,
            bytes,
        )
    }

    fn index(&mut self, defs: Vec<Definition>, block: Option<usize>, bytes: usize) -> Result<()> {
        self.bytes += bytes;
        ensure!(self.bytes <= 96 * MIB, "Graph exceeds package index limit");
        for (offset, def) in defs.into_iter().enumerate() {
            if !self.seen.insert(def.drv_path.clone()) {
                continue;
            }
            self.edges += def.dependencies.len();
            let position = self.rows.len();
            ensure!(
                self.edges <= MAX_EDGES && position < MAX_ROWS,
                "Too many package edges or nodes"
            );
            let mut input_count = 0;
            for input in def.dependencies {
                let parents = self.parents.entry(input).or_default();
                // All occurrences of an edge for this row arrive together.
                if parents.last() != Some(&position) {
                    parents.push(position);
                    input_count += 1;
                }
            }
            self.rows.push(Row {
                drv_path: def.drv_path,
                name: def.name,
                system: def.system,
                attributes: def.attributes,
                identities: def.identities,
                block,
                offset,
                input_count,
                reverse: Vec::new(),
            });
        }
        Ok(())
    }

    fn finish(self) -> Catalog {
        let mut rows: Vec<_> = self.rows.into_iter().enumerate().collect();
        rows.sort_unstable_by(|(_, a), (_, b)| a.drv_path.cmp(&b.drv_path));
        let mut positions = vec![0; rows.len()];
        for (pos, (original, _)) in rows.iter().enumerate() {
            positions[*original] = pos;
        }
        let rows = rows
            .into_iter()
            .map(|(_, mut row)| {
                if let Some(parents) = self.parents.get(&row.drv_path) {
                    row.reverse = parents.iter().map(|&p| positions[p]).collect();
                }
                row
            })
            .collect();
        Catalog::new(rows, None)
    }
}

struct Recent<T> {
    entries: IndexMap<String, (T, usize)>,
    bytes: usize,
    capacity: usize,
}

impl<T: Clone> Recent<T> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: IndexMap::new(),
            bytes: 0,
            capacity,
        }
    }
    fn get(&mut self, key: &str) -> Option<T> {
        let (k, v) = self.entries.shift_remove_entry(key)?;
        let item = v.0.clone();
        self.entries.insert(k, v);
        Some(item)
    }
    fn put(&mut self, key: String, item: T, cost: usize) {
        if cost > self.capacity {
            return;
        }
        if let Some((_, n)) = self.entries.shift_remove(&key) {
            self.bytes -= n;
        }
        while self.bytes + cost > self.capacity {
            if let Some((_, (_, n))) = self.entries.shift_remove_index(0) {
                self.bytes -= n;
            }
        }
        self.entries.insert(key, (item, cost));
        self.bytes += cost;
    }
}

struct Cache {
    summaries: Recent<(i64, Arc<Value>)>,
    sources: Recent<Arc<Source>>,
    catalogs: Recent<Arc<Catalog>>,
    details: Recent<Arc<Vec<Value>>>,
    failures: Recent<i64>,
    pending: HashSet<String>,
}

pub struct Views {
    cache: Mutex<Cache>,
    builders: Semaphore,
    readers: Semaphore,
    queries: Semaphore,
    waiting: Semaphore,
    ready: Notify,
}

pub fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS package_index_pages (
      id TEXT NOT NULL, page INTEGER NOT NULL, roots INTEGER NOT NULL,
      last_path TEXT NOT NULL, data BLOB NOT NULL,
      PRIMARY KEY(id, page)
    ) STRICT;",
    )?;
    Ok(())
}

impl Default for Views {
    fn default() -> Self {
        Self::new()
    }
}

impl Views {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(Cache {
                summaries: Recent::new(8 * MIB),
                sources: Recent::new(16 * MIB),
                catalogs: Recent::new(48 * MIB),
                details: Recent::new(4 * MIB),
                failures: Recent::new(64),
                pending: HashSet::new(),
            }),
            builders: Semaphore::new(1),
            readers: Semaphore::new(4),
            queries: Semaphore::new(4),
            waiting: Semaphore::new(32),
            ready: Notify::new(),
        }
    }
    pub(super) async fn acquire(&self) -> ApiResult<tokio::sync::SemaphorePermit<'_>> {
        // Several dependent panels may load together. Bound the queue as well
        // as the number of simultaneously decoded dictionaries.
        let _waiting = self
            .waiting
            .try_acquire()
            .map_err(|_| ApiError::new(503, "Package readers busy"))?;
        self.queries
            .acquire()
            .await
            .map_err(|_| ApiError::new(503, "Stopping"))
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }
    // Metadata and generation must come from the same SQLite snapshot.
    // Active workflows depend on the heartbeat clock and cannot be reused.
    pub fn project_runs(
        &self,
        conn: &Connection,
        runs: &[Value],
        now_ms: i64,
        stale_after_ms: i64,
    ) -> Result<Value> {
        if conn.is_autocommit() {
            return project::project_runs(conn, runs, now_ms, stale_after_ms);
        }
        let mut summaries = Vec::with_capacity(runs.len());
        for run in runs {
            let id = s(&run["id"]);
            let generation = crate::store::view_revision(conn, id)?;
            if let Some((revision, summary)) = self.cache().summaries.get(id)
                && revision == generation
            {
                summaries.push((*summary).clone());
                continue;
            }
            let summary =
                project::project_run(conn, run, now_ms, stale_after_ms, true)?["run"].take();
            if summary["github"]["status"] == "completed" {
                let cost = 1024 + serde_json::to_vec(&summary)?.len() * 3;
                self.cache().summaries.put(
                    id.to_owned(),
                    (generation, Arc::new(summary.clone())),
                    cost,
                );
            }
            summaries.push(summary);
        }
        let mut out = json!({"schemaVersion":1,"revision":crate::store::revision(conn)?,"now":now_ms as f64/1000.});
        out["runs"] = Value::Array(summaries);
        Ok(out)
    }
    pub(super) fn source(&self, conn: &Connection, run: &Value, stale: i64) -> Result<Arc<Source>> {
        let id = s(&run["id"]);
        let generation = crate::store::view_revision(conn, id)?;
        let now = crate::now_ms();
        if let Some(source) = self.cache().sources.get(id)
            && source.generation == generation
            && (!source.receiving || now - source.now < 5000)
        {
            return Ok(source);
        }
        let source = Arc::new(Source::load(conn, run, now, stale, generation)?);
        let cost = source.cost()?;
        self.cache()
            .sources
            .put(id.to_owned(), source.clone(), cost);
        Ok(source)
    }
}

pub async fn wait_index(app: &App) {
    loop {
        let ready = app.views.ready.notified();
        if app.views.cache().pending.is_empty() {
            break;
        }
        tokio::select! { _ = ready => {}, _ = app.shutdown.cancelled()=> break }
    }
}

async fn read(app: &App, id: &str) -> Result<Vec<u8>> {
    let _permit = app.views.readers.acquire().await?;
    tokio::select! { block=app.read_block(id)=>block, _ = app.shutdown.cancelled()=>anyhow::bail!("Stopping") }
}

pub(super) async fn definition(app: &App, view: &View, row: &Row) -> Result<Option<Value>> {
    let Some(block) = row.block else {
        return Ok(view
            .source
            .inline
            .iter()
            .find(|d| d["drvPath"] == row.drv_path)
            .cloned());
    };
    let Some(id) = view.source.blocks.get(block) else {
        anyhow::bail!("Invalid block")
    };
    let cached = app.views.cache().details.get(id);
    let defs = match cached {
        Some(block) => block,
        None => {
            let bytes = read(app, id).await?;
            let cost = 4 * bytes.len();
            let defs: Arc<Vec<Value>> = Arc::new(serde_json::from_slice(&bytes)?);
            app.views
                .cache()
                .details
                .put(id.to_owned(), defs.clone(), cost);
            defs
        }
    };
    Ok(defs
        .get(row.offset)
        .filter(|d| d["drvPath"] == row.drv_path)
        .or_else(|| defs.iter().find(|d| d["drvPath"] == row.drv_path))
        .cloned())
}

fn save(app: &App, key: &str, catalog: Catalog) -> Result<()> {
    let mut pages = Vec::new();
    let mut size = 0;
    for rows in catalog.rows.chunks(1024) {
        let json = serde_json::to_vec(rows)?;
        size += json.len();
        ensure!(size <= MAX_INDEX, "Package index exceeds size limit");
        pages.push((
            &rows.last().unwrap().drv_path,
            zstd::bulk::compress(&json, 3)?,
        ));
    }
    app.db.write(|tx| {
        let mut insert = tx.prepare(
            "INSERT INTO package_index_pages(id,page,roots,last_path,data) VALUES (?,?,?,?,?)",
        )?;
        tx.execute("DELETE FROM package_index_pages WHERE id = ?", [key])?;
        for (page, (last, data)) in pages.iter().enumerate() {
            insert.execute(rusqlite::params![
                key,
                page as i64,
                catalog.roots as i64,
                last,
                data
            ])?;
        }
        tx.execute(
            "DELETE FROM package_index_pages WHERE id IN (
            SELECT id FROM (
              SELECT id, sum(sum(length(data))) OVER (ORDER BY max(rowid) DESC) AS bytes
              FROM package_index_pages GROUP BY id
            ) WHERE bytes > ?)",
            [32 * MIB as i64],
        )?;
        Ok(())
    })?;
    app.views
        .cache()
        .catalogs
        .put(key.to_owned(), Arc::new(catalog), 2 * size + 1024);
    Ok(())
}

// Queue just the dictionary references. Holding all observations until an
// earlier remote plan finishes would defeat the source cache budget.
struct Plan {
    key: String,
    blocks: Vec<String>,
    inline: Arc<Vec<Value>>,
    planner_count: usize,
}

async fn build(app: &App, source: Plan) -> Result<()> {
    let _slot = app.views.builders.acquire().await?;
    let mut builder = Builder::default();
    builder.add(
        &source.inline[..source.planner_count],
        None,
        serde_json::to_vec(source.inline.as_slice())?.len(),
    )?;
    // Keep only four blocks in flight. The stream yields in dictionary order
    // even if remote reads complete in a different order.
    let mut blocks = stream::iter(source.blocks.into_iter().enumerate())
        .map(|(i, id)| async move { (i, read(app, &id).await) })
        .buffered(4);
    while let Some((i, block)) = blocks.next().await {
        let data = block?;
        builder.index(serde_json::from_slice(&data)?, Some(i), data.len())?;
        tokio::task::yield_now().await;
    }
    builder.add(&source.inline[source.planner_count..], None, 0)?;
    let app = app.clone();
    let key = source.key.clone();
    tokio::task::spawn_blocking(move || save(&app, &key, builder.finish())).await?
}

fn read_catalog(
    conn: &Connection,
    source: &Source,
    history: Option<&str>,
) -> Result<Option<(Catalog, usize, bool)>> {
    if source.blocks.is_empty() {
        let size = serde_json::to_vec(source.inline.as_slice())?.len();
        let mut builder = Builder::default();
        builder.add(&source.inline, None, size)?;
        return Ok(Some((builder.finish(), size, false)));
    }
    if let Some(path) = history && let Some((bytes,roots)) = conn.query_row(
        "SELECT data,roots FROM package_index_pages WHERE id=? AND last_path>=? ORDER BY page LIMIT 1",
        [&source.key,path],|r|Ok((r.get::<_,Vec<u8>>(0)?,r.get::<_,u32>(1)? as usize))).optional()? {
        let page = zstd::bulk::decompress(&bytes,MAX_INDEX)?;
        let cat = Catalog::new(serde_json::from_slice(&page)?,Some(roots));
        if cat.by_path.contains_key(path) {return Ok(Some((cat,page.len(),true)));}
    }
    let mut stmt =
        conn.prepare_cached("SELECT data FROM package_index_pages WHERE id=? ORDER BY page")?;
    let mut pages = stmt.query([&source.key])?;
    let mut size = 0;
    let mut rows = Vec::new();
    while let Some(row) = pages.next()? {
        let page = zstd::bulk::decompress(row.get_ref(0)?.as_blob()?, MAX_INDEX - size)?;
        size += page.len();
        rows.extend(serde_json::from_slice::<Vec<Row>>(&page)?);
    }
    if rows.is_empty() {
        return Ok(None);
    }
    ensure!(
        rows.len() <= MAX_ROWS
            && rows
                .iter()
                .flat_map(|r| r.reverse.iter())
                .all(|&i| i < rows.len()),
        "Invalid package index"
    );
    Ok(Some((Catalog::new(rows, None), size, false)))
}

pub(super) async fn lookup(app: &App, run: &Value, history: Option<&str>) -> Result<View> {
    let run = run.clone();
    let history = history.map(String::from);
    let app = app.clone();
    let db = app.db.clone();
    db.read(move |conn| {
        let source = app.views.source(conn, &run, app.stale_after_ms)?;
        let key = &source.key;
        let mut view = View::new(source.clone());
        {
            let mut cache = app.views.cache();
            if let Some(catalog) = cache.catalogs.get(key) {
                view.catalog = catalog;
                return Ok(view);
            }
            view.pending = cache.pending.contains(key);
            view.unavailable = cache
                .failures
                .get(key)
                .is_some_and(|until| until > crate::now_ms());
            if view.pending || view.unavailable {
                return Ok(view);
            }
        }
        if let Ok(Some((catalog, size, partial))) = read_catalog(conn, &source, history.as_deref())
        {
            let cost = size * 2 + 256 * catalog.rows.len() + 1024;
            view.catalog = Arc::new(catalog);
            view.partial = partial;
            if !partial {
                app.views
                    .cache()
                    .catalogs
                    .put(key.to_owned(), view.catalog.clone(), cost);
            }
            return Ok(view);
        }
        // Missing or damaged pages are rebuilt from the verified blocks.
        let mut cache = app.views.cache();
        if let Some(catalog) = cache.catalogs.get(key) {
            view.catalog = catalog;
        } else if source.blocks.is_empty() || cache.pending.len() >= 16 {
            view.unavailable = true;
        } else {
            view.pending = true;
            if cache.pending.insert(key.clone()) {
                let app = app.clone();
                let plan = Plan {
                    key: key.clone(),
                    blocks: source.blocks.clone(),
                    inline: source.inline.clone(),
                    planner_count: source.planner_count,
                };
                let key = key.clone();
                tokio::runtime::Handle::current().spawn(async move {
                    let outcome = build(&app, plan).await;
                    let mut cache = app.views.cache();
                    if outcome.is_err() {
                        cache.failures.put(key.clone(), crate::now_ms() + 30_000, 1);
                    }
                    cache.pending.remove(&key);
                    app.views.ready.notify_waiters();
                });
            }
        }
        Ok(view)
    })
    .await
}
