//! The `--read-only` guard for Oracle: default-deny on the shared Oracle lexer
//! ([`crate::oracle_script`]).
//!
//! One `SELECT` (or `WITH …`) without PL/SQL, without anything that writes,
//! locks or changes a sequence, without database links and without the
//! built-in packages that reach files, the network or the job queue. A
//! user-defined function still looks like a column (`SELECT pkg.do_it FROM
//! dual`), so the hard limit is an account that can only read. The driver adds
//! a read-only transaction around the statement.

use crate::oracle_script::{Token, TokenKind, lex, statements};

/// Words that write, lock or define. All are reserved in Oracle, so none can be
/// an unquoted column name; `INTO`, `UPDATE` also cover `SELECT … INTO` and
/// `FOR UPDATE`.
const REFUSED_WORDS: [&str; 11] = [
    "insert", "update", "delete", "into", "create", "alter", "drop", "grant", "revoke", "lock",
    "rename",
];
/// Package prefixes that reach outside the query (files, network, jobs, locks,
/// web output).
const REFUSED_PREFIXES: [&str; 5] = ["DBMS_", "UTL_", "OWA_", "APEX_", "CTX_"];
/// Packages and types with those powers that no prefix covers.
const REFUSED_NAMES: [&str; 8] = [
    "OWA",
    "HTP",
    "HTF",
    "HTTPURITYPE",
    "URIFACTORY",
    "DBURITYPE",
    "XDBURITYPE",
    // a locator to a file on the server, which `TO_CLOB` then reads
    "BFILENAME",
];
/// The parts of an otherwise refused package that only read.
const ALLOWED_MEMBERS: [(&str, &str); 4] = [
    ("DBMS_LOB", "SUBSTR"),
    ("DBMS_LOB", "GETLENGTH"),
    ("DBMS_LOB", "INSTR"),
    ("DBMS_METADATA", "GET_DDL"),
];

/// Refuse text the server might read otherwise than the lexer does: all of
/// it, comments and what the splitter drops included.
fn check_characters(query: &str) -> Result<(), String> {
    let (tokens, open) = lex(query);
    if let Some(open) = open {
        return Err(format!("unterminated {open}"));
    }
    if query.contains('\0') {
        return Err("a NUL character is not allowed".to_string());
    }
    let literal = |at: usize| {
        tokens.iter().any(|token| {
            matches!(token.kind, TokenKind::Text | TokenKind::Quoted)
                && (token.start..token.end()).contains(&at)
        })
    };
    let lone_return = query
        .match_indices('\r')
        .any(|(at, _)| query.as_bytes().get(at + 1) != Some(&b'\n') && !literal(at));
    if lone_return {
        return Err("a carriage return without a line feed is not allowed".to_string());
    }
    // what is between two tokens was skipped as white space
    let mut end = 0;
    let gaps = tokens.iter().map(|token| (token.start, token.end()));
    for (from, to) in gaps.chain([(query.len(), query.len())]) {
        if !query[end..from]
            .bytes()
            .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            return Err("only spaces, tabs and line breaks may separate words".to_string());
        }
        end = to;
    }
    Ok(())
}

pub(super) fn check_oracle(query: &str) -> Result<(), String> {
    check_characters(query)?;
    let found = statements(query);
    let statement = match found.as_slice() {
        [statement] => &query[statement.range.clone()],
        [] => return Err("the statement is empty".to_string()),
        _ => return Err("only one statement at a time is allowed".to_string()),
    };
    let (mut tokens, _) = lex(statement);
    tokens.retain(|token| token.kind != TokenKind::Comment);

    let first = tokens.iter().find(|token| !token.is_punct('('));
    if !first.is_some_and(|token| token.is_word("select") || token.is_word("with"))
        || !tokens.iter().any(|token| token.is_word("select"))
    {
        return Err("only SELECT and WITH queries are allowed".to_string());
    }

    for (at, token) in tokens.iter().enumerate() {
        let next = tokens.get(at + 1);
        match token.kind {
            TokenKind::Text | TokenKind::Comment => continue,
            TokenKind::Number => {
                // `1for update` is read as a number and a keyword by the
                // server: do not guess where the name starts
                if next.is_some_and(|next| {
                    next.start == token.end()
                        && matches!(next.kind, TokenKind::Word | TokenKind::Number)
                }) {
                    return Err("put a space after a number".to_string());
                }
                continue;
            }
            TokenKind::Word | TokenKind::Punct if !token.text.is_ascii() => {
                return Err("quote names that are not plain ASCII".to_string());
            }
            _ => {}
        }
        if token.is_punct('@') {
            return Err("database links (@) are not allowed".to_string());
        }
        if token.is_word("with")
            && next.is_some_and(|next| next.is_word("function") || next.is_word("procedure"))
        {
            return Err("PL/SQL in a query (WITH FUNCTION/PROCEDURE) is not allowed".to_string());
        }
        if token.kind == TokenKind::Word
            && let Some(word) = REFUSED_WORDS.iter().find(|word| token.is_word(word))
        {
            return Err(format!(
                "{} is not allowed (it writes, locks or defines)",
                word.to_ascii_uppercase()
            ));
        }
        if token.is_word("external") && next.is_some_and(|next| next.is_punct('(')) {
            return Err("inline external tables are not allowed".to_string());
        }
        if let Some(name) = token.name() {
            check_name(name, at, &tokens)?;
        }
    }
    Ok(())
}

fn check_name(name: &str, at: usize, tokens: &[Token<'_>]) -> Result<(), String> {
    let name = name.to_ascii_uppercase();
    let after_dot = at > 0 && tokens[at - 1].is_punct('.');
    if after_dot && name == "NEXTVAL" {
        return Err("NEXTVAL advances a sequence".to_string());
    }
    let refused = REFUSED_NAMES.contains(&name.as_str())
        || REFUSED_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix));
    if !refused {
        return Ok(());
    }
    let member = tokens
        .get(at + 1)
        .filter(|dot| dot.is_punct('.'))
        .and_then(|_| tokens.get(at + 2))
        .and_then(Token::name)
        .map(str::to_ascii_uppercase);
    let allowed = member.is_some_and(|member| {
        ALLOWED_MEMBERS
            .iter()
            .any(|(package, part)| *package == name && *part == member)
    });
    if allowed {
        Ok(())
    } else {
        Err(format!(
            "{name} is not allowed (it can reach outside the query)"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::DatabaseType;
    use rstest::rstest;

    #[rstest]
    #[case("SELECT 1 FROM dual")]
    #[case("select * from emp;")]
    #[case("SELECT * FROM emp\n/\n")]
    #[case("WITH d AS (SELECT deptno FROM dept) SELECT * FROM d")]
    #[case("(SELECT 1 FROM dual) UNION ALL (SELECT 2 FROM dual)")]
    #[case("-- top\n/* hint */ SELECT /*+ FULL(e) */ * FROM emp e")]
    #[case("SELECT 'delete from emp; drop table x' FROM dual")]
    #[case("SELECT q'[it's an update]' FROM dual")]
    #[case("SELECT \"UPDATE\", \"DELETE\".id FROM t \"INTO\"")]
    #[case("SELECT e.*, d.dname FROM emp e, dept d WHERE e.deptno = d.deptno (+)")]
    #[case("SELECT level FROM dual CONNECT BY level <= 3")]
    #[case("SELECT * FROM emp ORDER BY sal DESC FETCH FIRST 5 ROWS ONLY")]
    #[case("SELECT seq.currval, nextval FROM t")]
    #[case("SELECT DBMS_LOB.SUBSTR(body, 100, 1), dbms_lob.getlength(body) FROM doc")]
    #[case("SELECT DBMS_METADATA.GET_DDL('TABLE', 'EMP') FROM dual")]
    #[case("SELECT \"données\" FROM t WHERE x = 'é'")]
    #[case("SELECT 1.5e3, 2f, .5 FROM dual WHERE a = 1 AND b = 2")]
    #[case("SELECT 1 -- a note\r\nFROM dual\r\n")]
    #[case("SELECT 'a\rb', \"c\u{a0}d\" FROM t -- caf\u{e9}\n")]
    fn reads_are_allowed(#[case] query: &str) {
        check_oracle(query).unwrap_or_else(|reason| panic!("{query}: {reason}"));
    }

    #[rstest]
    // not a query
    #[case("")]
    #[case("-- nothing")]
    #[case("INSERT INTO t VALUES (1)")]
    #[case("UPDATE t SET a = 1")]
    #[case("DELETE t")]
    #[case("MERGE INTO t USING s ON (t.id = s.id) WHEN MATCHED THEN UPDATE SET t.a = 1")]
    #[case("CREATE TABLE t (a NUMBER)")]
    #[case("DROP TABLE t")]
    #[case("TRUNCATE TABLE t")]
    #[case("GRANT SELECT ON t TO u")]
    #[case("BEGIN DELETE FROM t; END;")]
    #[case("DECLARE x NUMBER; BEGIN NULL; END;")]
    #[case("CALL p()")]
    #[case("COMMIT")]
    #[case("ROLLBACK")]
    #[case("SET TRANSACTION READ WRITE")]
    #[case("ALTER SESSION SET READ_ONLY = FALSE")]
    #[case("EXPLAIN PLAN FOR SELECT 1 FROM dual")]
    #[case("LOCK TABLE t IN EXCLUSIVE MODE")]
    // several statements, however they are separated
    #[case("SELECT 1 FROM dual; DELETE FROM t")]
    #[case("SELECT 1 FROM dual\n/\nDELETE FROM t")]
    #[case("SELECT 1 /* /* */; DELETE FROM t")]
    #[case("SELECT '\\'; DROP TABLE t")]
    #[case("SELECT q'[']' FROM dual; DROP TABLE t")]
    // inline PL/SQL, locks, sequences, links
    #[case("WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1; END; SELECT f FROM dual")]
    #[case("WITH /* c */ PROCEDURE p IS BEGIN NULL; END; SELECT 1 FROM dual")]
    #[case("SELECT * FROM (WITH FUNCTION f RETURN NUMBER IS BEGIN RETURN 1")]
    #[case("SELECT * FROM emp FOR UPDATE")]
    #[case("SELECT * FROM emp WHERE id = 1FOR UPDATE")]
    #[case("SELECT * FROM emp FOR/**/UPDATE SKIP LOCKED")]
    #[case("SELECT seq.NEXTVAL FROM dual")]
    #[case("SELECT \"SEQ\".\"NEXTVAL\" FROM dual")]
    #[case("SELECT s . /*x*/ nextval FROM dual")]
    #[case("SELECT * FROM emp@prod")]
    // packages that act
    #[case("SELECT DBMS_LOCK.SLEEP(10) FROM dual")]
    #[case("SELECT sys.dbms_random.value FROM dual")]
    #[case("SELECT \"SYS\".\"DBMS_LDAP\".init('h', 1) FROM dual")]
    #[case("SELECT UTL_HTTP.REQUEST('http://x') FROM dual")]
    #[case("SELECT httpuritype('http://x').getclob() FROM dual")]
    #[case("SELECT htp.p FROM dual")]
    #[case("SELECT DBMS_LOB.FILEOPEN(f) FROM t")]
    #[case("SELECT DBMS_LOB FROM t")]
    #[case("SELECT * FROM EXTERNAL ((a NUMBER) TYPE oracle_loader)")]
    // unreadable
    #[case("SELECT 'open FROM dual")]
    #[case("SELECT /* open FROM dual")]
    #[case("SELECT \u{ff44}elete FROM dual")]
    #[case("SELECT 1\0 FROM dual")]
    #[case("SELECT 1 FROM dual; \0")]
    #[case("SELECT 1 FROM dual; /* open")]
    // Oracle ends a `--` comment at `\n` only: what follows a lone `\r` is
    // still the comment there, and must not hide the next lines here
    #[case(
        "WITH --\r'\n FUNCTION f RETURN NUMBER IS PRAGMA AUTONOMOUS_TRANSACTION; BEGIN DELETE FROM t; COMMIT; RETURN 1; END; SELECT f FROM dual --'"
    )]
    #[case(
        "WITH -- \r/*\nFUNCTION f RETURN NUMBER IS BEGIN DELETE FROM emp; RETURN 1; END;\nSELECT f FROM dual -- */"
    )]
    #[case("SELECT * FROM t --\r'\nFOR UPDATE --'")]
    #[case("SELECT s --\r'\n.NEXTVAL FROM dual --'")]
    #[case("SELECT * FROM t --\r\"\n@prod --\"")]
    #[case(
        "SELECT 1 FROM dual -- \r/*\nUNION ALL SELECT UTL_HTTP.REQUEST('http://x') FROM dual -- */"
    )]
    // other separators the server may not read as white space
    #[case("SELECT 1\rFROM dual")]
    #[case("SELECT 1\u{c}FROM dual")]
    #[case("SELECT 1\u{a0}FROM dual")]
    #[case("SELECT 1\u{2028}FROM dual")]
    #[case("WITH")]
    #[case("SELECT TO_CLOB(BFILENAME('D', 'f')) FROM dual")]
    fn everything_else_is_refused(#[case] query: &str) {
        assert!(check_oracle(query).is_err(), "{query} passed");
    }

    #[test]
    fn the_shared_guard_uses_it() {
        let violation = crate::safety::check_read_only("DELETE FROM t", &DatabaseType::Oracle)
            .expect_err("a write");
        assert!(violation.to_string().starts_with("read-only mode: "));
        assert!(
            crate::safety::check_read_only("SELECT 1 FROM dual", &DatabaseType::Oracle).is_ok()
        );
        // the broker has no classifier for Oracle
        assert!(
            crate::safety::classify_for_broker("SELECT 1 FROM dual", &DatabaseType::Oracle)
                .is_err()
        );
    }
}
