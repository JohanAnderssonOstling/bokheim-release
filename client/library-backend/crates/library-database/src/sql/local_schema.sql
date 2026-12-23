-- Current device-local indexes, scanner clocks and directory intents.
CREATE TABLE collection_inspection_pending(content_hash BLOB PRIMARY KEY REFERENCES book(content_hash) ON DELETE CASCADE) STRICT, WITHOUT ROWID;
CREATE INDEX idx_local_content_alias_book ON local_content_alias(book_id);
CREATE INDEX idx_local_file_content_directory ON local_file_content(dir_id);
CREATE INDEX idx_author_name_key_identity ON author_name_key(author_identity_id);

CREATE INDEX idx_book_content_checksum ON book_content(canonical_hash);
CREATE TABLE local_purged_directory(id TEXT PRIMARY KEY) STRICT, WITHOUT ROWID;

-- Scanner guards track all inventory mutations, including ones that do not
-- enqueue native work. Keep the last revision per book for bounded refreshes.
CREATE TABLE local_scan_clock(singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL, tree_revision INTEGER NOT NULL) STRICT;
INSERT INTO local_scan_clock VALUES(1,1,1);
CREATE TABLE local_scan_changed_book(content_hash BLOB PRIMARY KEY, revision INTEGER NOT NULL) STRICT, WITHOUT ROWID;
CREATE INDEX idx_local_scan_changed_revision ON local_scan_changed_book(revision);
CREATE TRIGGER scan_book_insert AFTER INSERT ON book BEGIN
    DELETE FROM local_book_cleanup WHERE content_hash=NEW.content_hash AND purge=1;
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT NEW.content_hash,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_book_update AFTER UPDATE ON book WHEN OLD.content_hash IS NOT NEW.content_hash OR OLD.deleted_at IS NOT NEW.deleted_at BEGIN
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT OLD.content_hash,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
    INSERT INTO local_scan_changed_book SELECT NEW.content_hash,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_book_delete BEFORE DELETE ON book BEGIN
    INSERT INTO local_book_cleanup VALUES(OLD.content_hash,1)
        ON CONFLICT(content_hash) DO UPDATE SET purge=1;
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT OLD.content_hash,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_book_dir_insert AFTER INSERT ON book_dir BEGIN
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT b.content_hash,c.revision FROM book b CROSS JOIN local_scan_clock c WHERE b.row_id=NEW.book_row_id AND c.singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_book_dir_update AFTER UPDATE ON book_dir BEGIN
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT b.content_hash,c.revision FROM book b CROSS JOIN local_scan_clock c WHERE b.row_id=OLD.book_row_id AND c.singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
    INSERT INTO local_scan_changed_book SELECT b.content_hash,c.revision FROM book b CROSS JOIN local_scan_clock c WHERE b.row_id=NEW.book_row_id AND c.singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_book_dir_delete AFTER DELETE ON book_dir BEGIN
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT b.content_hash,c.revision FROM book b CROSS JOIN local_scan_clock c WHERE b.row_id=OLD.book_row_id AND c.singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_local_file_projection_insert AFTER INSERT ON local_file_projection BEGIN
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT NEW.content_hash,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_local_file_projection_update AFTER UPDATE ON local_file_projection BEGIN
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT OLD.content_hash,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
    INSERT INTO local_scan_changed_book SELECT NEW.content_hash,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_local_file_projection_delete AFTER DELETE ON local_file_projection BEGIN
    UPDATE local_scan_clock SET revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_book SELECT OLD.content_hash,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(content_hash) DO UPDATE SET revision=excluded.revision;
END;
-- Decoded canonical registers survive removal of disposable directory rows.
CREATE TABLE local_directory_intent(id TEXT PRIMARY KEY, parent_id TEXT, name TEXT, lifecycle INTEGER);
CREATE INDEX local_directory_intent_parent ON local_directory_intent(parent_id);
CREATE INDEX local_directory_intent_lifecycle ON local_directory_intent(lifecycle);
CREATE INDEX sync_placement_directory ON sync_state_version(state_subkey,state_key) WHERE state_kind='placement' AND body IS NOT NULL;
CREATE TABLE local_scan_changed_directory(id TEXT PRIMARY KEY, revision INTEGER NOT NULL);
CREATE INDEX local_scan_changed_directory_revision ON local_scan_changed_directory(revision);
INSERT INTO local_scan_changed_directory SELECT id,revision FROM dir CROSS JOIN local_scan_clock;
CREATE TRIGGER scan_dir_insert AFTER INSERT ON dir BEGIN
    UPDATE local_scan_clock SET revision=revision+1,tree_revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_directory SELECT NEW.id,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_dir_update AFTER UPDATE ON dir WHEN (OLD.id,OLD.parent_id,OLD.name,OLD.deleted_at) IS NOT (NEW.id,NEW.parent_id,NEW.name,NEW.deleted_at) BEGIN
    UPDATE local_scan_clock SET revision=revision+1,tree_revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_directory SELECT NEW.id,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(id) DO UPDATE SET revision=excluded.revision;
    INSERT INTO local_scan_changed_directory SELECT OLD.id,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER scan_dir_delete AFTER DELETE ON dir BEGIN
    UPDATE local_scan_clock SET revision=revision+1,tree_revision=revision+1 WHERE singleton=1;
    INSERT INTO local_scan_changed_directory SELECT OLD.id,revision FROM local_scan_clock WHERE singleton=1
        ON CONFLICT(id) DO UPDATE SET revision=excluded.revision;
END;

-- Browser book bytes and their logical availability share the library transaction.
CREATE TABLE local_book_file(book_id BLOB PRIMARY KEY, physical_name TEXT NOT NULL UNIQUE, byte_length INTEGER NOT NULL CHECK(byte_length>=0)) STRICT, WITHOUT ROWID;
