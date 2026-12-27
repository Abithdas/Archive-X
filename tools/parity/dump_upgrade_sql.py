"""Write the statements and column lists Python's database opening uses, for the Rust upgrade (`crates/ax-db/src/upgrade.rs`) to run.

    python tools/parity/dump_upgrade_sql.py            # rewrite crates/ax-db/schema/upgrade.json
    python tools/parity/dump_upgrade_sql.py --check    # exit 1 if the committed file is out of date

SQLite keeps the text of every CREATE statement (and rewrites it for each ALTER TABLE ... ADD COLUMN), so an upgraded database is only the one
Python makes when Rust runs the same text, comments and spaces included. Copying that text by hand would be a source of differences, so this
script reads it out of the Python functions themselves:

* `ddl`: every CREATE / DROP / ALTER statement that is a plain string (or an f-string made only of module constants), keyed
  `<function>:<verb> <object>`; an `executescript` block is `<function>:script`;
* `columns`: the dictionaries of added columns (`{"name": "TYPE"}`) in those functions, keyed `<function>:<variable>` (a dictionary iterated
  directly is `<function>:items`), and the module constants of the same kind.

Statements built from loop variables (one ALTER per column, the change counters' triggers) are put together by the Rust side from these lists
and are checked, like everything else, by `tools/parity/check_db_upgrade.py`, which upgrades the same old databases with both and compares them.
"""
from __future__ import annotations

import ast
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
OUT = ROOT / "crates" / "ax-db" / "schema" / "upgrade.json"

# (module, file, functions): the functions Database() runs while it opens, in that order
SOURCES = [
    ("telegram_archive.ai.ai_persistence", "telegram_archive/ai/ai_persistence.py", ["AIPersistence.ensure_schema", "AIPersistence.migrate_legacy_schema"]),
    ("telegram_archive.core.database", "telegram_archive/core/database.py", [
        "Database.init_schema", "Database._migrate_columns", "Database._migrate_entity_identity",
        "Database._migrate_job_orchestration_schema_locked", "Database._migrate_execution_lane_schema_locked",
        "Database._migrate_resource_lease_schema_locked", "Database._migrate_job_journal_schema_locked", "Database._create_v6_indexes",
    ]),
    ("telegram_archive.core.resource_registry", "telegram_archive/core/resource_registry.py", ["_ensure_resource_schema"]),
    ("telegram_archive.core.library_ready", "telegram_archive/core/library_ready.py", ["guard", "install", "create_view"]),
    ("telegram_archive.core.change_tracking", "telegram_archive/core/change_tracking.py", ["install"]),
    ("telegram_archive.core.telegram_registry", "telegram_archive/core/telegram_registry.py", ["ensure_telegram_registry"]),
    ("telegram_archive.engines.delivery_ledger", "telegram_archive/engines/delivery_ledger.py", ["ensure_delivery_ledger_schema"]),
]

OBJECT = re.compile(r"^\s*(CREATE|DROP)\s+(?:UNIQUE\s+|TEMP\s+)?(?:VIRTUAL\s+)?(TABLE|INDEX|VIEW|TRIGGER)\s+(?:IF\s+(?:NOT\s+)?EXISTS\s+)?(\w+)", re.I)
ALTER = re.compile(r"^\s*ALTER\s+TABLE\s+(\w+)\s+ADD\s+COLUMN\s+(\w+)", re.I)


def _find(tree: ast.Module, qualified: str) -> ast.FunctionDef:
    nodes = tree.body
    *outer, name = qualified.split(".")
    for part in outer:
        nodes = next(n for n in nodes if isinstance(n, ast.ClassDef) and n.name == part).body
    return next(n for n in nodes if isinstance(n, ast.FunctionDef) and n.name == name)


def _text(node: ast.AST, module_globals: dict) -> str | None:
    """The statement's text when it is known without running the function: a constant, or an f-string of module constants."""
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        return node.value
    if isinstance(node, ast.JoinedStr):
        parts = []
        for value in node.values:
            if isinstance(value, ast.Constant):
                parts.append(str(value.value))
            elif isinstance(value, ast.FormattedValue) and isinstance(value.value, ast.Name) and value.conversion == -1 \
                    and value.format_spec is None and isinstance(module_globals.get(value.value.id), str):
                parts.append(module_globals[value.value.id])
            else:
                return None   # built from the function's own variables: the Rust side puts it together
        return "".join(parts)
    return None


def _key(func: str, sql: str) -> str | None:
    m = OBJECT.match(sql)
    if m:
        return f"{func}:{m.group(1).lower()} {m.group(3)}"
    m = ALTER.match(sql)
    if m:
        return f"{func}:alter {m.group(1)}.{m.group(2)}"
    return None


def _column_dict(node: ast.AST):
    try:
        value = ast.literal_eval(node)
    except ValueError:
        return None
    if isinstance(value, dict) and value and all(isinstance(k, str) for k in value):
        if all(isinstance(v, str) for v in value.values()) or all(isinstance(v, dict) for v in value.values()):
            return value
    return None


def build() -> dict:
    import importlib
    ddl: dict[str, str] = {}
    columns: dict[str, object] = {}
    for module_name, file, functions in SOURCES:
        module = importlib.import_module(module_name)
        tree = ast.parse((ROOT / file).read_text(encoding="utf-8"))
        short = module_name.rsplit(".", 1)[1]
        for qualified in functions:
            fn = _find(tree, qualified)
            func = f"{short}.{qualified.rsplit('.', 1)[-1]}"
            scripts = 0
            for node in ast.walk(fn):
                if isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute) and node.func.attr in ("execute", "executescript") and node.args:
                    sql = _text(node.args[0], vars(module))
                    if sql is None:
                        continue
                    if node.func.attr == "executescript":
                        key = f"{func}:script" + (f"{scripts}" if scripts else "")
                        scripts += 1
                    else:
                        key = _key(func, sql)
                        if key is None:
                            continue
                    if key in ddl and ddl[key] != sql:
                        raise SystemExit(f"two different statements for {key}")
                    ddl[key] = sql
                elif isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
                    value = _column_dict(node.value)
                    if value is not None:
                        columns[f"{func}:{node.targets[0].id}"] = value
                elif isinstance(node, ast.For) and isinstance(node.iter, ast.Call) and isinstance(node.iter.func, ast.Attribute) \
                        and node.iter.func.attr == "items" and isinstance(node.iter.func.value, ast.Dict):
                    value = _column_dict(node.iter.func.value)
                    if value is not None:
                        columns[f"{func}:items"] = value
    from telegram_archive.core import change_tracking, content_mode, library_ready, placeholders
    from telegram_archive.engines import preview_prefetch
    performer_sets = [("video_performers", "local_video_performers"), ("video_performers",), ("local_video_performers",)]
    constants = {
        "content_mode.VISIBILITY_COLUMNS": content_mode.VISIBILITY_COLUMNS,
        # scope -> table -> event -> trigger
        "change_tracking.triggers": {scope: {table: {event: change_tracking._trigger_sql(scope, table, event) for event in ("INSERT", "UPDATE", "DELETE")}
                                             for table in tables} for scope, tables in change_tracking.SCOPES.items()},
        "library_ready._RULE_COLUMNS": list(library_ready._RULE_COLUMNS),
        "library_ready._NEEDS": list(library_ready._NEEDS),
        "library_ready._triggers": library_ready._triggers(),
        # the performer tables that exist -> the trigger of each
        "placeholders.performer_triggers": {",".join(tables): {t: placeholders._trigger(t, "performer_id", "performers", "unknown performer", tables) for t in tables}
                                           for tables in performer_sets},
        "placeholders.studio_trigger": placeholders._trigger("video_studios", "studio_id", "studios", "unknown studio", ("video_studios",)),
        # the preview frame folders the channel-id repair moves and checks (preview_frames_path, frame_quality_sync)
        "preview_prefetch.frames": {name: getattr(preview_prefetch, name) for name in
                                    ("PREVIEW_VERSION", "FRAME_COUNT", "REPRESENTATIVE_FRAME_INDEX", "MIN_FRAME_BYTES", "MIN_DISTINCT_FRAMES")},
    }
    return {"ddl": ddl, "columns": columns, "constants": constants}


def render() -> str:
    return json.dumps(build(), indent=1, ensure_ascii=False) + "\n"


def main() -> int:
    text = render()
    if "--check" in sys.argv:
        if not OUT.exists() or OUT.read_text(encoding="utf-8") != text:
            print("upgrade.json is out of date: run python tools/parity/dump_upgrade_sql.py and review the diff (the Rust upgrade runs it)")
            return 1
        print("upgrade.json is current")
        return 0
    OUT.write_text(text, encoding="utf-8")
    print(f"wrote {OUT.relative_to(ROOT)} ({len(text) // 1024} KiB)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
