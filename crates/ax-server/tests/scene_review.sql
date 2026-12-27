-- The library behind GET /api/metadata/scene-match-review, read by crates/ax-server/tests/native_route.rs and by
-- tools/tests/test_rust_scene_review.py, which runs Python's own route over it and keeps scene_review_expected.json (the answers the Rust
-- test compares with) up to date. Tables are made from crates/ax-db/schema/schema.json by both, with no defaults, so every mark is set here.
INSERT INTO settings(key,value) VALUES ('content_mode','"sfw"');
INSERT INTO channels(telegram_id,title,content_rating) VALUES ('-501','Sfw Chan','sfw'),('-502','Adult Chan','nsfw'),('-503','  ','sfw'),('-504','Zeta','sfw');
INSERT INTO performers(id,name,aliases,provider_ids,content_rating) VALUES
  (21,'Ava Stone','["A. Stone", "unknown", 7]','{"StashDB": "s-21"}','sfw'),
  (22,'Unknown Performer',NULL,NULL,'sfw'),
  (23,'Kim',NULL,'{" stashdb ": ["x-1", "x-1b"], "": "z"}','sfw'),
  (24,'Lee',NULL,NULL,'sfw'),
  (31,'Adult Name',NULL,NULL,'nsfw'),
  (32,'!!!',NULL,NULL,'sfw'),
  (25,NULL,NULL,NULL,'sfw');
INSERT INTO studios(id,name,aliases,provider_ids,content_rating) VALUES
  (21,'Sun Media','["Sunny"]','{"tpdb": ["t-9"]}','sfw'),
  (22,'Unknown Studio',NULL,NULL,'sfw'),
  (31,'Adult Co',NULL,NULL,'nsfw');
INSERT INTO media(id,source_channel,source_message_id,filename,title,duration,site_name,identification_state,metadata_source) VALUES
  (1,'-501',101,'a.mp4','A',120,NULL,'UNIDENTIFIED',NULL),
  (2,'-501',102,'b.mp4','B',60.5,'Velvet','PARTIAL',NULL),
  (3,'-501',103,'c.mp4',NULL,30,NULL,'MATCHED',NULL),
  (4,'-502',104,'d.mp4','D',40,NULL,'UNIDENTIFIED',NULL),
  (5,'-501',105,'e.mp4','E',50,NULL,'REPAIR',NULL),
  (6,'-503',106,'f.mp4','F',0,NULL,'PARTIAL',NULL),
  (7,'-501',107,'g.mp4','G',NULL,'unknown','',' Needs_Review'),
  (8,'-504',108,'h.mp4','H',8,NULL,'VERIFIED',NULL),
  (9,'-502',109,'i.mp4','I',9,NULL,'REPAIR',NULL),
  (10,'-501',110,'j.mp4','J',10,NULL,'UNIDENTIFIED',NULL),
  (11,'-501',111,'k.mp4','K',11,NULL,'UNIDENTIFIED',NULL),
  (12,'-501',112,'l.mp4','L',12,NULL,'UNIDENTIFIED',NULL),
  (13,'-501',113,'m.mp4','M',13,NULL,'rejected',NULL),
  (14,'-505',114,'n.mp4','N',14,NULL,'UNIDENTIFIED',NULL),
  (15,'-501',0,'o.mp4','O',15,NULL,'UNIDENTIFIED',NULL),
  (16,'-501',116,'p.mp4','P',16,NULL,'UNIDENTIFIED',NULL),
  (17,'-501',117,'q.mp4','Q',17,NULL,'UNIDENTIFIED',NULL);
-- 2 has a performer and a studio (its site); 6 a local performer and a studio; 7 only the Unknown placeholder; 8 a performer, no studio;
-- 10 a performer known by provider id; 11 a studio known by provider id; 12 a performer and 17 a studio of the other mode (the conflict
-- check sees every mode, as Python's does, but the page shows none of their names); 16 a performer whose name has no letters; 5 one with no name
INSERT INTO video_performers(video_id,performer_id) VALUES (2,21),(7,22),(8,24),(10,23),(12,31),(16,32),(9,31),(5,25);
INSERT INTO local_video_performers(video_id,performer_id) VALUES (6,24),(6,24);
INSERT INTO video_studios(video_id,studio_id) VALUES (6,21),(11,21),(9,31),(8,22),(17,31);
INSERT INTO metadata_suggestions(id,video_id,provider,provider_record_id,confidence,score,reason,payload,status,created_at,updated_at) VALUES
  (1,1,'stashdb','abc','HIGH',0.92,NULL,'{"title": "Scene One", "performer_details": [{"name": "Ava Stone"}, "Bo"], "studio": "", "site": "Velvet", "site_url": "https://velvet", "date": "2024-02-03", "image": "https://img/1.jpg", "images": [{"url": "https://img/1.jpg"}, " http://img/2.jpg ", "ftp://no", 5, {"src": "HTTPS://img/4.jpg"}], "poster": {"large": "https://img/3.jpg", "small": ["https://img/5.jpg", "https://img/6.jpg", "https://img/7.jpg"]}, "_archive_match": {"evidence": ["title", "duration"], "dimension_scores": {"title": 0.82, "duration": 1, "n": null}}, "_archive_website_variant_conflict": 1, "url": "  ", "links": {"a": 5, "b": "https://link/1"}}','PENDING','2025-01-01','2025-01-02'),
  (2,1,'TPDB ','r/2','LOW',0.5,'fixture','{"_archive_match": {"evidence_text": "Strong title"}, "thumbnail": "https://t/2", "release_date": "2023", "performers": "Solo", "site": "Here", "studio_url": "https://s"}','PENDING','2025-01-01','2025-01-03'),
  (3,2,'tpdb','r3','LOW',0.6,NULL,'{"performers": ["Mia"]}','PENDING','2025-01-01','2025-01-01'),
  (4,2,'tpdb','r4','MEDIUM',0.6,NULL,'{"performer_details": [{"name": "ava-stone"}], "studio": {"name": "VELVET"}, "_archive_reason": "name agreement", "_archive_match": {"evidence": "ab"}}','PENDING','2025-01-01','2025-01-04'),
  (5,2,'tpdb','r5','LOW',0.3,NULL,'{"studio": "Other Co"}','PENDING','2025-01-01','2025-01-01'),
  (6,2,'stashdb','r6','LOW',0.3,'','{"site": [{"name": "Elsewhere", "aliases": ["velvet"]}], "performers": [{"name": "Zed", "aliases": "A. Stone"}], "_archive_match": {"evidence": []}}','PENDING','2025-01-01','2025-01-01'),
  (7,3,'tpdb','r7','HIGH',0.99,NULL,'{}','PENDING','2025-01-01','2025-01-01'),
  (8,4,'tpdb','r8','HIGH',0.8,NULL,'{"title": "Adult Scene", "performers": ["Adult Name"]}','PENDING','2025-01-01','2025-01-01'),
  (9,10,'stashdb','r9','LOW',1.5,NULL,'{"performer_details": [{"name": "Kimberly", "provider_ids": {"STASHDB": "x-1b"}}]}','PENDING','2025-01-01','2025-01-01'),
  (10,10,'stashdb','r10','LOW',-0.2,NULL,'{"performer_details": [{"name": "Kimberly", "id": "x-2"}]}','PENDING','2025-01-01','2025-01-01'),
  (11,10,'other','r11','LOW',0.0025,NULL,'{"performer_details": [{"name": "Kimberly", "provider": "stashdb", "provider_id": "x-1"}], "id": "q"}','PENDING','2025-01-01','2025-01-01'),
  (12,11,'tpdb','r12','LOW',0.123456,NULL,'{"studio": "Different", "studio_id": "t-9"}','PENDING','2025-01-01','2025-01-01'),
  (13,11,'tpdb','r13','LOW',0.0005,NULL,'{"studio": "Different", "studio_id": "t-9", "field_provenance": {"studio_id": "stashdb"}}','PENDING','2025-01-01','2025-01-01'),
  (14,11,'tpdb','r14','LOW',NULL,NULL,'{"site": "Sunny", "studio_provider_ids": {"tpdb": ["nope"]}}','PENDING','2025-01-01','2025-01-01'),
  (15,12,'tpdb','r15','LOW',0.4,NULL,'{"performers": ["Someone"]}','PENDING','2025-01-01','2025-01-01'),
  (16,13,'tpdb','r16','LOW',0.4,NULL,'[1, 2]','PENDING','2025-01-01','2025-01-01'),
  (17,14,NULL,NULL,NULL,0.45,'from a folder','not json','PENDING',NULL,NULL),
  (18,15,'tpdb','','LOW',0.45,NULL,'{"id": "p-18", "image": ["https://a", {"image": "https://b"}], "links": {"x": "http://l"}}','PENDING','2025-01-01','2025-01-01'),
  (19,16,'tpdb','r19','LOW',0.45,NULL,'{"performers": ["Someone"]}','PENDING','2025-01-01','2025-01-01'),
  (20,1,'tpdb','r20','LOW',0.95,NULL,'{}','REJECTED','2025-01-01','2025-01-01'),
  (21,5,'tpdb','r21','LOW',0.2,NULL,'{}','DISMISSED','2025-01-01','2025-01-01'),
  (22,11,'tpdb','r22','LOW',0.31,NULL,'{"source": " TPDB", "studio": "Different", "studio_id": "t-9"}','PENDING','2025-01-01','2025-01-01'),
  (23,17,'tpdb','r23','LOW',0.3,NULL,'{"studio": "Other"}','PENDING','2025-01-01','2025-01-01'),
  (24,2,'tpdb','r24','LOW',0.3,NULL,'{"studio": "!!!"}','PENDING','2025-01-01','2025-01-01'),
  (25,11,'tpdb','r25','LOW',0.3,NULL,'{"source": "stashdb", "studio": "Different", "studio_id": "t-9", "field_provenance": {"studio_id": "tpdb"}}','PENDING','2025-01-01','2025-01-01'),
  (26,13,'tpdb','r26','LOW',-0.3,NULL,'{}','PENDING','2025-01-01','2025-01-01');
-- the performer a suggestion names, and a payload with both an image and a thumbnail (read by /api/media/suggestions too)
UPDATE metadata_suggestions SET suggested_performer_id=21, suggested_performer_name='Ava Stone', payload=json_set(payload,'$.thumbnail','https://t/1')
 WHERE id=1;
