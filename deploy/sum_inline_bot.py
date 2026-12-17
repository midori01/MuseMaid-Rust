#!/usr/bin/env python3
"""Inline handler for @midori_sum_bot (Muse VM only).

Answers inline queries whose text is a ,sum request id: reads
data/sum/<id>.rich.html written by plugins/sum.py and returns an
InlineQueryResultArticle with InputRichMessageContent, so the summary
is sent as a RichMessage (collapsible <details> sections) even though
the user account is not Premium. Only the owner's queries are answered
with content. Stdlib only; Bot API via HTTPS_PROXY env.
"""
import json
import os
import re
import time
import urllib.request

BASE = os.path.dirname(os.path.abspath(__file__))
SUM_DIR = os.path.join(BASE, "data", "sum")
OWNER_ID = int(os.environ.get("MUSEMAID_SUM_OWNER_ID", "0"))
ID_RE = re.compile(r"^[0-9a-f]{12}$")


def api(token, method, payload=None, timeout=40):
    req = urllib.request.Request(
        f"https://api.telegram.org/bot{token}/{method}",
        data=json.dumps(payload or {}).encode(),
        headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def answer(token, query):
    qid = query["id"]
    text = (query.get("query") or "").strip()
    from_id = (query.get("from") or {}).get("id")
    results = []
    if from_id == OWNER_ID and ID_RE.match(text):
        path = os.path.join(SUM_DIR, f"{text}.rich.html")
        try:
            with open(path, encoding="utf-8") as f:
                rich_html = f.read()
        except OSError:
            rich_html = None
        if rich_html:
            results = [{
                "type": "article",
                "id": text,
                "title": "群组总结",
                "description": "发送折叠版总结",
                "input_message_content": {"rich_message": {"html": rich_html}},
            }]
            print(f"answered inline {text} len={len(rich_html)}", flush=True)
        else:
            print(f"inline {text}: rich html not found", flush=True)
    else:
        print(f"inline ignored from={from_id} q={text[:32]!r}", flush=True)
    api(token, "answerInlineQuery", {
        "inline_query_id": qid, "results": results,
        "cache_time": 0, "is_personal": True,
    })


def main():
    with open(os.path.join(SUM_DIR, "bot_token"), encoding="utf-8") as f:
        token = f.read().strip()
    me = api(token, "getMe")["result"]
    print(f"sum inline bot @{me['username']} up", flush=True)
    offset = None
    while True:
        try:
            payload = {"timeout": 30, "allowed_updates": ["inline_query"]}
            if offset is not None:
                payload["offset"] = offset
            updates = api(token, "getUpdates", payload, timeout=45).get("result", [])
            for u in updates:
                offset = u["update_id"] + 1
                if "inline_query" in u:
                    try:
                        answer(token, u["inline_query"])
                    except Exception as e:  # keep polling
                        print(f"answer failed: {e!r}", flush=True)
        except Exception as e:
            print(f"poll failed: {e!r}", flush=True)
            time.sleep(5)


if __name__ == "__main__":
    main()
