-- Full metadata stays off frequently read browse rows.
CREATE TABLE IF NOT EXISTS book_metadata(
    book_row_id INTEGER PRIMARY KEY REFERENCES book(row_id) ON DELETE CASCADE,
    metadata BLOB
) STRICT;

-- Base language codes used by browse filters.
CREATE TABLE IF NOT EXISTS book_collection(
    book_row_id INTEGER NOT NULL REFERENCES book(row_id) ON DELETE CASCADE,
    collection_id TEXT NOT NULL,
    name TEXT NOT NULL,
    position TEXT,
    PRIMARY KEY(book_row_id,collection_id)
);
CREATE INDEX IF NOT EXISTS book_collection_members ON book_collection(collection_id,book_row_id);

-- Base language codes used by browse filters.
create table if not exists book_language(
    book_row_id     INTEGER not null references book(row_id) on delete cascade,
    language        TEXT not null,
    primary key(book_row_id, language)
);

-- Contributor names and roles use one position sequence per book.
create table if not exists book_contributor(
    book_row_id         INTEGER not null references book(row_id) on delete cascade,
    position        INTEGER not null check(position >= 0),
    author_identity_id INTEGER not null references author_identity(id) on delete cascade,
    name            TEXT not null,
    sort_name       TEXT,
    role            BLOB not null check(typeof(role) = 'blob' and length(role) = 3),
    primary key(book_row_id, position)
);

create table if not exists book_unified_concept(
    book_row_id     INTEGER not null references book(row_id) on delete cascade,
    concept_id INTEGER not null check(concept_id > 0),
    mapper_version  INTEGER not null check(mapper_version >= 0),
    primary key(book_row_id,concept_id)
);

create table if not exists author_identity(
    id              INTEGER primary key autoincrement,
    stable_id       TEXT not null unique,
    -- Import supplies the name equivalence rule for unresolved candidates.
    -- Stable IDs identify people; names alone do not.
    name TEXT not null,
    is_provisional  INTEGER not null default 1 check(is_provisional in (0, 1))
);
