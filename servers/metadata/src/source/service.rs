use super::{
    batch,
    enrichment::{attach_authors, attach_rich_fields, load_work_bisac_classifications},
    DESCRIPTION_SCHEMA_VERSION,
};
use crate::*;

#[derive(Clone)]
pub(crate) struct Resolver {
    pub(crate) state: Arc<ResolverState>,
}
pub(crate) struct ResolverState {
    pub(crate) database: PathBuf,
    pub(crate) pool: Pool<SqliteConnectionManager>,
    pub(crate) snapshot: SnapshotDescription,
}

impl Resolver {
    #[cfg(feature = "builder")]
    pub(crate) fn open(database: &Path, description_database: Option<&Path>) -> Result<Self, MetadataError> {
        Self::open_with_inputs(database, description_database, None, &[])
    }

    pub(crate) fn open_with_inputs(database: &Path, description_database: Option<&Path>, providers: Option<&Path>, indexes: &[(&str, &super::Index)]) -> Result<Self, MetadataError> {
        let database = database.canonicalize().map_err(error)?;
        let pool = super::openlibrary::open_catalogue_pool(&database, description_database, providers, indexes)?;
        let (schema_version, dump_date, imported_at_ms) = {
            let connection = pool.get().map_err(error)?;
            let snapshot = connection.query_row("SELECT schema_version,dump_date,imported_at_ms FROM snapshot WHERE singleton=1", (), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))).map_err(error)?;
            (snapshot.0, snapshot.1, snapshot.2)
        };
        if schema_version != SCHEMA_VERSION {
            return Err(MetadataError::from(format!("unsupported metadata database schema {schema_version}; expected {SCHEMA_VERSION}")));
        }
        let c = query_connection(&pool)?;
        if description_database.is_some() {
            let (description_schema, description_dump_date): (i64, String) =
                c.query_row("SELECT schema_version,dump_date FROM work_descriptions.description_snapshot WHERE singleton=1", (), |row| Ok((row.get(0)?, row.get(1)?))).map_err(error)?;
            if description_schema != DESCRIPTION_SCHEMA_VERSION || description_dump_date != dump_date {
                return Err(MetadataError::from(format!("description sidecar must use schema {DESCRIPTION_SCHEMA_VERSION} and dump date {dump_date}; got schema {description_schema} and date {description_dump_date}")));
            }
        }
        c.prepare("SELECT provider,isbn13,status,classifications,subjects FROM provider_result LIMIT 0").map_err(error)?;
        {
            super::validate_source(&c)?;
            if c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='wikidata_ingestion')", [], |r| r.get::<_, bool>(0)).map_err(error)? {
                let status: String = c.query_row("SELECT status FROM wikidata_ingestion WHERE id=1", [], |r| r.get(0)).map_err(error)?;
                if status != "complete" {
                    return Err(MetadataError::from("authority ingestion is incomplete"));
                }
            }
        }
        drop(c);
        let imported_at_ms = u64::try_from(imported_at_ms).map_err(|_| MetadataError::from("metadata snapshot has an invalid import timestamp".to_owned()))?;
        Ok(Self { state: Arc::new(ResolverState { database, pool, snapshot: SnapshotDescription { dump_date, imported_at_ms } }) })
    }

    #[cfg(feature = "builder")]
    pub(crate) fn enrich_rich(&self, isbns: Vec<String>) -> Result<Vec<RichIsbnMetadataResult>, MetadataError> {
        self.enrich_on(&*self.connection()?, isbns)
    }

    pub(crate) fn enrich_on(&self, connection: &Connection, isbns: Vec<String>) -> Result<Vec<RichIsbnMetadataResult>, MetadataError> {
        if isbns.is_empty() || isbns.len() > MAX_ISBNS_PER_REQUEST {
            return Err(MetadataError::from(format!("between 1 and {MAX_ISBNS_PER_REQUEST} ISBNs are required")));
        }
        let mut metadata = batch::lookup_many(connection, isbns)?;
        attach_authors(connection, &mut metadata)?;
        let work_ids = metadata.iter().flat_map(|result| &result.matches).filter_map(|matched| matched.open_library_work_id.as_deref().and_then(|value| open_library_id(value, 'W'))).collect::<BTreeSet<_>>();
        let descriptions = super::descriptions::load(connection, &work_ids, "isbn_work_description", "work_id")?;
        let bisac = load_work_bisac_classifications(connection, &work_ids)?;
        attach_rich_fields(connection, &mut metadata, &descriptions, &bisac)?;
        super::loc_dump::enrich_many(connection, &mut metadata)?;
        Ok(metadata)
    }

    pub(crate) fn connection(&self) -> Result<QueryConnection, MetadataError> {
        query_connection(&self.state.pool)
    }
}
