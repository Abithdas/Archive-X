"""The repair of rows keyed on a channel's raw positive id must reach the delivery history too."""
from telegram_archive.core.database import Database
from telegram_archive.engines.delivery_ledger import repair_legacy_channel_peer_ids

NOW = "2026-01-01T00:00:00+00:00"


def _delivery(db, channel, message_id):
    db.conn.execute(
        "INSERT INTO archive_x_deliveries(source_kind,source_channel,source_message_id,destination_channel,destination_video_message_id,"
        "destination_thumbnail_message_id,identity_key,filename,file_size,duration,width,height,fps,bitrate,codec,audio_codec,caption,"
        "action,status,verified_at,error,created_at,updated_at) VALUES('local','',0,?,?,0,?,'f',1,1,1,1,1,1,'','','','copy','VERIFIED',?,'',?,?)",
        (channel, message_id, f"k{channel}:{message_id}", NOW, NOW, NOW),
    )


def test_delivery_history_under_a_raw_channel_id_moves_to_the_channel(tmp_path):
    db = Database(tmp_path / "t.db")
    try:
        with db.lock:
            db.conn.execute("INSERT INTO channels(telegram_id,title,updated_at) VALUES('-1001002','Films',?)", (NOW,))
            _delivery(db, "1002", 50)        # the channel has its own record of this one: the raw copy goes
            _delivery(db, "-1001002", 50)
            _delivery(db, "1002", 51)        # moved
            db.conn.execute("INSERT INTO automation_delivery_fingerprints(destination_channel,destination_video_id,item_key,raw_oshash,created_at) "
                            "VALUES('1002',51,'a','h',?)", (NOW,))
            db.conn.execute("INSERT INTO automation_items(item_key,source_url,title,retry_count,status,destination_channel,created_at,updated_at) "
                            "VALUES('i','u','t',0,'DONE','1002',?,?)", (NOW, NOW))
            db.conn.commit()
        # archive_x_deliveries has an INTEGER PRIMARY KEY: "SELECT rowid" names the column "id", and reading item["rowid"] stopped the repair
        repair_legacy_channel_peer_ids(db)
        deliveries = sorted(tuple(r) for r in db.conn.execute("SELECT destination_channel,destination_video_message_id FROM archive_x_deliveries"))
        assert deliveries == [("-1001002", 50), ("-1001002", 51)]
        assert [tuple(r) for r in db.conn.execute("SELECT destination_channel FROM automation_delivery_fingerprints")] == [("-1001002",)]
        assert [tuple(r) for r in db.conn.execute("SELECT destination_channel FROM automation_items")] == [("-1001002",)]
    finally:
        db.close()
