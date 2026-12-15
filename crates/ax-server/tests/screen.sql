-- The rows behind GET /api/screen/of-media and /api/screen/calendar.ics, read by crates/ax-server/tests/native_route.rs and by
-- tools/tests/test_rust_screen.py, which runs Python's own routes over it and keeps screen_expected.json (the answers the Rust test compares
-- with) up to date. Tables are made from crates/ax-db/schema/schema.json by both, with no defaults. Air dates are relative to SQLite's
-- date('now'); both tests write each of those days as <D+n> before comparing.
INSERT INTO settings(key,value) VALUES ('content_mode','"sfw"');
INSERT INTO channels(telegram_id,title,username,role,in_library,content_rating,holds) VALUES
  ('-801','Films','f','channel',1,'sfw','both'),
  ('-802','Adult','a','channel',1,'nsfw','both');
INSERT INTO media(id,source_channel,source_message_id,filename) VALUES
  (1,'-801',1,'matrix.mkv'),(2,'-801',2,'bb1.mkv'),(3,'-801',3,'bb2.mkv'),(4,'-801',4,'alpha.mkv'),(5,'-801',5,'alpha2.mkv'),
  (6,'-801',6,'none.mkv'),(7,'-802',7,'adult.mkv'),(8,'-802',8,'bb-adult.mkv'),(9,'-801',9,'istanbul.mkv'),(10,'-801',10,'ten.mkv'),
  (12,'-801',12,'pending.mkv'),(13,'-801',13,'emile.mkv'),(14,'-801',14,'zed.mkv'),(15,'-801',15,'untitled.mkv');
INSERT INTO screen_titles(id,kind,title,year,poster) VALUES
  (10,'movie','The Matrix',1999,'/m.jpg'),
  (11,'tv','breaking Bad',2008,'http://img/bb.jpg'),
  (12,'tv','Alpha',NULL,NULL),
  (13,'movie','alpha',2001.5,''),
  (14,NULL,NULL,NULL,'/n.jpg'),
  (15,'tv','Émile, the; Show',2020,'/e.jpg'),
  (16,'tv','Adult Show',2010,'/a.jpg'),
  (17,'movie','İstanbul',2000,'/i.jpg'),
  (18,'movie','Ten',2000,X'00'),
  (19,'tv','Zed éééééééééééééééééééééééééééééééééééééééééééééééééé',2021,'/z.jpg'),
  (20,'tv',NULL,NULL,NULL);
INSERT INTO media_screen(media_id,title_id,season,episode,state) VALUES
  (1,10,NULL,NULL,'MATCHED'),(2,11,1,1,'MATCHED'),(3,11,1,2,'MATCHED'),(4,12,1,1,'MATCHED'),(5,13,NULL,NULL,'MATCHED'),
  (6,14,NULL,NULL,'MATCHED'),(7,16,1,1,'MATCHED'),(8,11,1,3,'MATCHED'),(9,17,NULL,NULL,'MATCHED'),(10,18,NULL,NULL,'MATCHED'),
  (11,15,1,1,'MATCHED'),(12,15,1,1,'PENDING'),(13,15,1,1,'MATCHED'),(14,19,1,1,'MATCHED'),(15,20,1,1,'MATCHED');
INSERT INTO screen_episodes(title_id,season,episode,name,air_date) VALUES
  (11,1,3,'Cat''s, in; the
Bag',date('now','+3 day')),
  (11,1,4,NULL,date('now')),
  (11,1,5,'',date('now','+30 day')),
  (11,2,1,'Late',date('now','+91 day')),
  (11,2,2,'Far',date('now','+200 day')),
  (11,2,3,'Too far',date('now','+366 day')),
  (11,0,9,'Past',date('now','-1 day')),
  (11,3,1,'Tomorrow',date('now','+1 day')),
  (11,3,2,'Sixty days on',date('now','+60 day')),
  (11,3,3,'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx',date('now','+20 day')),
  (12,NULL,1,'No season',date('now','+3 day')),
  (12,1,2,'Dated text',date('now','+6 day') || 'x'),
  (16,1,1,'Adult ep',date('now','+5 day')),
  (19,1,1,'ééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééé',date('now','+10 day')),
  (20,1,1,'Untitled',date('now','+4 day')),
  (10,1,1,'A movie has no episodes',date('now','+4 day')),
  (15,1,1,'Ep' || char(13) || char(10) || 'x\y',date('now','+2 day'));
