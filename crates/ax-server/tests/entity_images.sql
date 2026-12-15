-- Performers and studios with stored pictures, for GET /api/performers/{id}/image and /api/studios/{id}/image.
-- Loaded by tools/tests/test_rust_entity_images.py (Python's routes) and by native_route.rs (the front door).
-- The pictures are short byte strings: neither side decodes them unless a smaller copy has to be made, which is Python's job.
INSERT INTO performers(id,name,image,content_rating) VALUES
 (1,'Ada','https://img.test/p1.jpg','sfw'),
 (2,'Bea','','nsfw'),
 (3,'Cy',' https://img.test/p3.jpg ','sfw'),
 (4,'Dee',NULL,'sfw'),
 (5,'Eve','https://img.test/p5.jpg','sfw'),
 (6,'Fay','https://img.test/new.jpg','sfw'),
 (7,'Gus',NULL,'sfw'),
 (8,'Hal','https://img.test/p8.jpg','sfw'),
 (9,'Ivy','https://img.test/p9.jpg','sfw'),
 (10,'Jo','https://img.test/p10.jpg','sfw'),
 (11,'Kai',NULL,NULL),
 (12,'Lu','https://img.test/p12.jpg','sfw'),
 (13,'Mo','','sfw');
INSERT INTO performer_image_cache(performer_id,url,mime,data) VALUES
 (1,'https://img.test/p1.jpg','image/png',x'89504e470d0a1a0a6f6e65'),
 (2,'https://img.test/old.jpg',NULL,x'ffd8ffe074776f'),
 (3,'https://img.test/p3.jpg','image/webp',x'52494646746872656521'),
 (6,'https://img.test/old.jpg','image/jpeg',x'ffd8ff6f6c64'),
 (7,'',NULL,x''),
 (8,'https://img.test/p8.jpg','text/plain',x'68656c6c6f'),
 (9,'https://img.test/p9.jpg','image/jpeg','not bytes'),
 (10,'https://img.test/p10.jpg','',x'ffd8ff31302d6d6173746572'),
 (11,'','image/gif',x'474946383961'),
 (12,'https://img.test/p12.jpg','image/jpeg',x'ffd8ff31322d6d6173746572'),
 (13,'',NULL,x'');
INSERT INTO studios(id,name,image,image_locked,content_rating) VALUES
 (1,'Acme','https://img.test/s1.png',0,'sfw'),
 (2,'Brix','',1,'nsfw'),
 (3,'Cove','manual-upload:s3',1,'sfw'),
 (4,'Dune',NULL,1,'sfw'),
 (5,'Echo','https://img.test/s5.png',1,'sfw');
INSERT INTO studio_image_cache(studio_id,url,mime,data) VALUES
 (1,'https://img.test/s1.png','image/png',x'89504e47733161636d65'),
 (2,'https://img.test/s2.png','image/svg+xml',x'3c7376672f3e'),
 (5,'https://img.test/s5.png','image/png',x'89504e477335656368f0');
