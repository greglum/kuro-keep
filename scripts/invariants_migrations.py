"""Migration SQL checks for Kurokeep versions >= 2025."""

import re


def check_migration_sql(rel: str, text: str) -> list[str]:
    """Enforce lock/statement timeouts and squawk annotations on migrations >= 2025."""
    issues = []
    stmts = []
    ignores = set()
    cur = []
    cur_line = None
    in_sq = False
    in_bc = False
    dollar_tag = None
    i = 0
    n = len(text)
    line = 1

    while i < n:
        ch = text[i]
        if dollar_tag is not None:
            if text.startswith(dollar_tag, i):
                i += len(dollar_tag)
                line += dollar_tag.count("\n")
                dollar_tag = None
                cur.append("''")
            else:
                if ch == "\n":
                    line += 1
                i += 1
            continue
        if in_sq:
            if ch == "'" and i + 1 < n and text[i + 1] == "'":
                i += 2
            elif ch == "'":
                in_sq = False
                cur.append("''")
                i += 1
            else:
                if ch == "\n":
                    line += 1
                i += 1
            continue
        if in_bc:
            if text.startswith("*/", i):
                in_bc = False
                i += 2
            else:
                if ch == "\n":
                    line += 1
                i += 1
            continue
        if text.startswith("--", i):
            nl = text.find("\n", i)
            comment = text[i + 2 : (n if nl == -1 else nl)]
            m = re.match(r"\s*squawk-ignore\s+(.*)", comment, re.I)
            if m:
                for tag in re.split(r"[\s,]+", m.group(1).strip()):
                    if tag:
                        ignores.add(tag.lower())
            i = n if nl == -1 else nl
            continue
        if text.startswith("/*", i):
            in_bc = True
            i += 2
            continue
        if ch == "'":
            in_sq = True
            if cur_line is None:
                cur_line = line
            i += 1
            continue
        if ch == "$":
            dm = re.match(r"\$(?:[A-Za-z_][A-Za-z0-9_]*)?\$", text[i:])
            if dm:
                dollar_tag = dm.group(0)
                if cur_line is None:
                    cur_line = line
                i += len(dollar_tag)
                continue
        if ch == ";":
            stmt_text = "".join(cur).strip()
            if stmt_text:
                stmts.append((cur_line or line, set(ignores), stmt_text))
            cur = []
            ignores = set()
            cur_line = None
            i += 1
            continue
        if ch == "\n":
            line += 1
            cur.append(" ")
            i += 1
            continue
        if cur_line is None and not ch.isspace():
            cur_line = line
        cur.append(ch)
        i += 1

    tail = "".join(cur).strip()
    if tail:
        stmts.append((cur_line or line, set(ignores), tail))

    has_lock_timeout = False
    has_stmt_timeout = False
    seen_ddl = False
    created_tables = set()

    for lineno, stmt_ignores, raw_stmt in stmts:
        norm = re.sub(r"\s+", " ", raw_stmt).strip()
        upper = norm.upper()
        if re.match(r"^SET\s+LOCAL\s+LOCK_TIMEOUT\b", upper):
            if not seen_ddl:
                has_lock_timeout = True
            continue
        if re.match(r"^SET\s+LOCAL\s+STATEMENT_TIMEOUT\b", upper):
            if not seen_ddl:
                has_stmt_timeout = True
            continue
        is_ddl = bool(re.match(r"^(?:CREATE|ALTER|DROP)\b", upper))
        if is_ddl:
            if not seen_ddl:
                seen_ddl = True
                if not has_lock_timeout or not has_stmt_timeout:
                    issues.append(
                        f"{rel}:{lineno}: migrations >= 2025 must set both SET LOCAL lock_timeout and SET LOCAL statement_timeout before DDL."
                    )
            ct = re.match(
                r"^CREATE\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?([A-Za-z_][A-Za-z0-9_.\"]*)",
                norm,
                re.I,
            )
            if ct:
                created_tables.add(ct.group(1).strip('"').lower())
                continue
            ci = re.match(
                r"^CREATE\s+(?:UNIQUE\s+)?INDEX\s+(CONCURRENTLY\s+)?(?:IF\s+NOT\s+EXISTS\s+)?(?:[A-Za-z_][A-Za-z0-9_.\"]*\s+)?ON\s+(?:ONLY\s+)?([A-Za-z_][A-Za-z0-9_.\"]*)",
                norm,
                re.I,
            )
            if ci and not ci.group(1):
                tbl = ci.group(2).strip('"').lower()
                if tbl not in created_tables and "require-concurrent-index-creation" not in stmt_ignores:
                    issues.append(
                        f"{rel}:{lineno}: CREATE INDEX without CONCURRENTLY on existing table '{tbl}' requires `-- squawk-ignore require-concurrent-index-creation`."
                    )
            if re.match(r"^DROP\s+INDEX\b", upper) and not re.match(r"^DROP\s+INDEX\s+CONCURRENTLY\b", upper):
                if "require-concurrent-index-deletion" not in stmt_ignores:
                    issues.append(
                        f"{rel}:{lineno}: DROP INDEX without CONCURRENTLY requires `-- squawk-ignore require-concurrent-index-deletion`."
                    )
            if re.match(r"^ALTER\s+TABLE\b", upper):
                if re.search(r"\bDROP\s+CONSTRAINT\b", upper) and "ban-drop-constraint" not in stmt_ignores:
                    issues.append(
                        f"{rel}:{lineno}: ALTER TABLE ... DROP CONSTRAINT requires `-- squawk-ignore ban-drop-constraint`."
                    )
                if (
                    re.search(r"\bADD\s+CONSTRAINT\b", upper)
                    and re.search(r"\b(?:CHECK|FOREIGN\s+KEY)\b", upper)
                    and not re.search(r"\bNOT\s+VALID\b", upper)
                    and "constraint-missing-not-valid" not in stmt_ignores
                ):
                    issues.append(
                        f"{rel}:{lineno}: ALTER TABLE ... ADD CONSTRAINT without NOT VALID requires `-- squawk-ignore constraint-missing-not-valid`."
                    )
                if (
                    re.search(r"\bDROP\s+COLUMN\b", upper)
                    or re.search(r"\bALTER\s+COLUMN\b[\s\S]*\bTYPE\b", upper)
                    or re.search(r"\bSET\s+NOT\s+NULL\b", upper)
                    or (
                        re.search(r"\bADD\s+(?:COLUMN\s+)?\S+[\s\S]*\bNOT\s+NULL\b", upper)
                        and not re.search(r"\bDEFAULT\b", upper)
                    )
                ) and not stmt_ignores:
                    issues.append(
                        f"{rel}:{lineno}: lock/rewrite-heavy ALTER TABLE statement requires an explicit `-- squawk-ignore` justification."
                    )
            if re.match(r"^DROP\s+TABLE\b", upper) and not stmt_ignores:
                issues.append(
                    f"{rel}:{lineno}: DROP TABLE requires an explicit `-- squawk-ignore` justification."
                )

    return issues
