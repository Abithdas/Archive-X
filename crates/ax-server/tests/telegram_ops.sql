-- The rows behind GET /api/operations/workflows and /api/media/caption-sync, read by crates/ax-server/tests/native_route.rs and by
-- tools/tests/test_rust_telegram_ops.py, which runs Python's own routes over it and keeps telegram_ops_expected.json (the answers the Rust
-- test compares with) up to date. Tables are made from crates/ax-db/schema/schema.json by both, with no defaults; the caption sync table is
-- Python's own (engines/caption_sync.py makes it on its first use), so it is made here.
INSERT INTO settings(key,value) VALUES ('content_mode','"sfw"');
INSERT INTO channels(telegram_id,title,username,image,image_source,title_locked,image_locked,role,in_library,content_rating,holds) VALUES
  ('-801','Safe Chan','safe',NULL,NULL,0,0,'channel',1,'sfw','both'),
  ('-802','Adult Chan','adult',NULL,NULL,0,0,'channel',1,'nsfw','videos');
INSERT INTO media(id,source_channel,source_message_id,filename) VALUES
  (1,'-801',11,'a.mp4'),(2,'-802',12,'b.mp4'),(3,'-801',13,'c.mp4'),(4,'-801',14,'d.mp4'),(5,'-802',15,'e.mp4');
CREATE TABLE telegram_caption_sync (media_id INTEGER PRIMARY KEY, source_channel TEXT NOT NULL, source_message_id INTEGER NOT NULL,
  status TEXT NOT NULL, caption_text TEXT, last_error TEXT, attempts INTEGER NOT NULL DEFAULT 0, last_attempt_at TEXT NOT NULL, synced_at TEXT);
INSERT INTO telegram_caption_sync VALUES
  (1,'-801',11,'SYNCED','Émile ☕ "quoted"\nsecond line',NULL,1,'2026-01-01T00:00:00+00:00','2026-01-01T00:00:05+00:00'),
  (2,'-802',12,'FAILED','adult caption','MESSAGE_NOT_MODIFIED',3,'2026-01-02T00:00:00+00:00',NULL),
  (4,'-801',14,'PENDING','','',0,'t',NULL),
  (99,'-801',99,'SYNCED','a video no longer in the catalogue',NULL,2,'t','t');
