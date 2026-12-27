-- The rows behind GET /api/telegram/channel-marks, /api/channels/{id}/edit, /api/local-folders/settings and /api/media/snapshot-suggestions,
-- read by crates/ax-server/tests/native_route.rs and by tools/tests/test_rust_marks.py, which runs Python's own routes over it and keeps
-- marks_expected.json (the answers the Rust test compares with) up to date. Tables are made from crates/ax-db/schema/schema.json by both, with
-- no defaults, so every mark is set here.
INSERT INTO settings(key,value) VALUES ('content_mode','"sfw"');
INSERT INTO channels(telegram_id,title,username,image,image_source,title_locked,image_locked,role,in_library,content_rating,holds) VALUES
  ('-701','Safe Chan','safe','http://img/1.jpg','telegram',0,1,'channel',1,'sfw','both'),
  ('-702','Adult Chan','adult',NULL,NULL,0,0,'channel',1,'nsfw','videos'),
  ('-703','  Unknown ',NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL),
  ('-704',NULL,NULL,NULL,NULL,0,0,'local',1,'sfw','photos'),
  ('-705','zed','z',NULL,NULL,1,0,'channel',0,'sfw','both'),
  ('-706','Unknown Channel','u',NULL,NULL,0,0,'channel',1,'nsfw','both'),
  ('-707','Émile ☕','e',NULL,NULL,0,0,'channel',1,'sfw','both'),
  ('-708','','',NULL,NULL,0,0,'channel',1,'sfw','both');
INSERT INTO media(id,source_channel,source_message_id,filename) VALUES
  (1,'-702',201,'a.mp4'),(2,'-701',202,'b.mp4'),(3,'-701',203,'c.mp4'),(4,'-705',204,'d.mp4'),(5,'-702',205,'e.mp4'),(6,'-702',0,'z.mp4');
INSERT INTO photo_library_items(id,channel_id,message_id) VALUES (1,'-701',1),(2,'-704',2),(3,'-704',3),(4,'-702',4);
INSERT INTO performers(id,name,content_rating) VALUES (1,'Ava Stone','nsfw'),(2,'Mia','sfw');
INSERT INTO studios(id,name,content_rating) VALUES (1,'Sun Media','nsfw');
INSERT INTO video_snapshot_suggestions(id,video_id,kind,entity_id,score,evidence_json,status,created_at,updated_at) VALUES
  (1,1,'performer',1,0.91,'{"faces": [[1, 2]], "matched": 3, "best": 0.5}','PENDING','t','t'),
  (2,1,'performer',2,0.5,'','PENDING','t','t'),
  (3,1,'studio',1,1,'{"watermark": "sun", "faces": 1, "watermark": "SUN"}','PENDING','t','t'),
  (4,1,'performer',9,0.7,NULL,'PENDING','t','t'),
  (5,1,'performer',1,0.99,'{}','REJECTED','t','t'),
  (6,2,'performer',2,0.25,'{"x": [1.5, "y"]}','PENDING','t','t'),
  (7,5,'studio',1,0.3,'not json','PENDING','t','t'),
  (8,6,'performer',1,0.6,'{}','PENDING','t','t');
