-- The library behind the `q` searches of GET /api/library, /api/performers, /api/studios and /api/tags, read by
-- crates/ax-server/tests/native_route.rs and by tools/tests/test_rust_list_search.py, which runs Python's own routes over it and keeps
-- list_search_expected.json (the answers the Rust test compares with) up to date. Tables are made from crates/ax-db/schema/schema.json by both
-- (the full-text tables, which are virtual, here), with no defaults, so every mark is set here.
INSERT INTO settings(key,value) VALUES ('content_mode','"sfw"');
INSERT INTO channels(telegram_id,title,in_library,content_rating,holds) VALUES ('-601','Safe Chan',1,'sfw','both'),('-602','Adult Chan',1,'nsfw','both');
INSERT INTO performers(id,name,aliases,normalized_name,canonical_key,gender,content_rating) VALUES
  (1,'Ava Stone','["Avalon"]','ava stone','avastone','Female','sfw'),
  (2,'Avery Lane',NULL,'avery lane','averylane','male','sfw'),
  (3,'Bulk Ava',NULL,'bulk ava','bulkava','Trans woman','nsfw'),
  (4,'Zoë Ray',NULL,'zoe ray',NULL,NULL,'sfw'),
  (5,'Unknown Performer',NULL,'unknown performer','unknownperformer',NULL,'sfw'),
  (6,'Lee',NULL,'lee','lee',NULL,'sfw'),
  (7,'Kim Ava',NULL,'kim ava','kimava',NULL,'sfw'),
  (8,'Ray-Ban Joe','["R. B. Joe"]','ray ban joe','raybanjoe','',  'sfw'),
  (9,'Abe Ava',NULL,'abe ava','abeava','female','sfw');
INSERT INTO studios(id,name,normalized_name,image,content_rating) VALUES
  (1,'Sun Media','sun media','http://img/sun.jpg','sfw'),
  (2,'Sunrise Co','sunrise co',NULL,'nsfw'),
  (3,'Unknown Studio','unknown studio',NULL,'sfw'),
  (4,'Moon Ltd','moon limited',NULL,'sfw'),
  (5,'Crème Café','creme cafe',NULL,'sfw');
INSERT INTO tags(id,name,normalized_name,content_rating) VALUES
  (1,'Outdoor','outdoor','sfw'),(2,'Indoor','indoor','sfw'),(3,'Outdoor Night','outdoor night','nsfw'),(4,'Studio Shot','studio shot','sfw'),
  (5,'café','cafe','sfw'),(6,'Unused','unused','sfw'),(7,'100% real','100 real','sfw');
INSERT INTO media(id,source_channel,source_message_id,filename,title,caption,size,duration,height,upload_date,created_at,favorite,scene_type,metadata_source) VALUES
  (1,'-601',101,'beach_day.mp4','Beach Day','sunny walk',100,60,1080,'2024-01-05','2024-01-05',0,'scene',NULL),
  (2,'-601',102,'moon.mp4','Night Moon',NULL,200,90,720,'2024-02-01','2024-02-01',1,'scene','stashdb'),
  (3,'-602',103,'adult.mp4','Adult Beach','beach after dark',300,30,2160,'2024-03-01','2024-03-01',0,'scene',NULL),
  (4,'-601',104,'file_four.mkv',NULL,NULL,400,10,480,'2024-04-01','2024-04-01',0,'movie',NULL),
  (5,'-601',0,'cafe.mp4','Café Talk','au café',50,5,1440,'','2024-05-01',0,'series','none'),
  (6,'-602',106,'night.mp4','Night Out',NULL,60,6,1080,'2024-06-01','2024-06-01',0,'scene',NULL),
  (7,'-601',107,'100pct.mp4','100% Real','real 100%',70,7,720,'2024-07-01','2024-07-01',0,'scene',NULL);
INSERT INTO video_performers(video_id,performer_id) VALUES (1,1),(2,2),(3,3),(3,1),(5,4),(6,7),(7,8),(4,5),(1,9),(2,9);
INSERT INTO local_video_performers(video_id,performer_id,created_at) VALUES (4,1,'2024-01-01'),(6,3,'2024-01-01');
INSERT INTO video_studios(video_id,studio_id) VALUES (1,1),(2,4),(3,2),(5,5),(6,1),(4,3);
INSERT INTO video_tags(video_id,tag_id,confidence) VALUES (1,1,1),(2,2,1),(3,3,1),(3,1,1),(4,4,1),(5,5,1),(6,3,1),(7,7,1);
INSERT INTO performer_image_cache(performer_id,url,mime,data,updated_at) VALUES (1,'u','image/jpeg',x'00','2024-01-01'),(2,'u','image/jpeg',x'','2024-01-01');
INSERT INTO studio_image_cache(studio_id,url,mime,data,updated_at) VALUES (1,'http://img/sun.jpg','image/jpeg',x'00','2024-02-02'),(4,'x','image/jpeg',x'00','2024-03-03');
CREATE VIRTUAL TABLE media_fts USING fts5(title, filename, caption, tokenize='unicode61 remove_diacritics 2', prefix='2 3 4 5 6 7 8 10 12');
CREATE VIRTUAL TABLE performer_fts USING fts5(name, aliases, tokenize='unicode61 remove_diacritics 2', prefix='2 3 4 5 6 7 8 10 12');
CREATE VIRTUAL TABLE tag_fts USING fts5(name, tokenize='unicode61 remove_diacritics 2', prefix='2 3 4 5 6 7 8 10 12');
CREATE VIRTUAL TABLE studio_fts USING fts5(name, tokenize='unicode61 remove_diacritics 2', prefix='2 3 4 5 6 7 8 10 12');
INSERT INTO media_fts(rowid,title,filename,caption) SELECT id,COALESCE(title,''),COALESCE(filename,''),COALESCE(caption,'') FROM media;
INSERT INTO performer_fts(rowid,name,aliases) SELECT id,name,COALESCE(aliases,'') FROM performers;
INSERT INTO tag_fts(rowid,name) SELECT id,name FROM tags;
INSERT INTO studio_fts(rowid,name) SELECT id,name FROM studios;
