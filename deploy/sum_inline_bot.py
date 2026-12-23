#!/usr/bin/env python3
"""Telegram bot that posts the summaries of -sum.

- Inline queries of the owner: the query is a request id, the answer the rich
  message in data/sum/<id>.rich.html. That way the owner's account can send it
  without Premium.
- Jobs in data/sum/bot_outbox/<id>.json: messages for members of the public
  groups, answered by <id>.ack.json. The bot must be in the group.
"""
import glob
import json
import os
import re
import time
import urllib.error
import urllib.request
import uuid

BASE = os.path.dirname(os.path.abspath(__file__))
SUM_DIR = os.path.join(BASE, "data", "sum")
OUTBOX = os.path.join(SUM_DIR, "bot_outbox")
OWNER_ID = int(os.environ.get("MUSEMAID_SUM_OWNER_ID", "0"))
ID_RE = re.compile(r"^[0-9a-f]{12}$")


def request(token, method, body, content_type, timeout):
    req = urllib.request.Request(
        f"https://api.telegram.org/bot{token}/{method}",
        data=body, headers={"Content-Type": content_type})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return json.load(r)["result"]
    except urllib.error.HTTPError as e:
        try:
            reason = json.load(e)["description"]
        except (ValueError, KeyError):
            reason = e
        raise RuntimeError(f"{method}: {reason}") from None


def api(token, method, payload=None, timeout=40):
    return request(token, method, json.dumps(payload or {}).encode(),
                   "application/json", timeout)


def api_upload(token, method, payload, name, path):
    """Call a method with a JPEG as field `name`."""
    boundary = uuid.uuid4().hex
    body = b""
    for key, value in payload.items():
        if not isinstance(value, str):
            value = json.dumps(value)
        body += (f"--{boundary}\r\nContent-Disposition: form-data; "
                 f'name="{key}"\r\n\r\n{value}\r\n').encode()
    with open(path, "rb") as f:
        body += (f"--{boundary}\r\nContent-Disposition: form-data; "
                 f'name="{name}"; filename="brief.jpg"\r\n'
                 "Content-Type: image/jpeg\r\n\r\n").encode() + f.read()
    body += f"\r\n--{boundary}--\r\n".encode()
    return request(token, method, body,
                   f"multipart/form-data; boundary={boundary}", 60)


def rich_message(html, photo=None):
    """The html shows `photo` as tg://photo?id=brief."""
    message = {"html": html}
    if photo:
        message["media"] = [
            {"id": "brief", "media": {"type": "photo", "media": photo}}]
    return message


def plain_text(markdown):
    lines = []
    for line in markdown.splitlines():
        line = line.replace("**>", "").replace("**", "")
        lines.append(line.removeprefix(">").strip().rstrip("|").rstrip())
    return "\n".join(lines).strip()[:4000]


def send_rich(token, target, html, photo):
    if not photo:
        return api(token, "sendRichMessage",
                   {**target, "rich_message": rich_message(html)})
    message = rich_message(html, "attach://brief")
    return api_upload(token, "sendRichMessage",
                      {**target, "rich_message": message}, "brief", photo)


def run_job(token, job):
    kind = job["kind"]
    chat = {"chat_id": job["chat_id"]}
    if chat["chat_id"] >= 0:
        raise ValueError("only groups are served")
    if kind == "edit_text":
        return api(token, "editMessageText", {
            **chat, "message_id": job["message_id"],
            "text": job["text"][:4000]})
    if kind == "delete":
        return api(token, "deleteMessage",
                   {**chat, "message_id": job["message_id"]})

    # In privacy mode the bot cannot see the message it replies to.
    target = {**chat, "reply_parameters": {
        "message_id": job["reply_to_message_id"],
        "allow_sending_without_reply": True}}
    if kind == "send_text":
        return api(token, "sendMessage",
                   {**target, "text": job["text"][:4000]})
    if kind != "send_rich":
        raise ValueError(f"unknown job kind {kind!r}")
    photo = job["photo_path"]
    if job["rich_html"]:
        try:
            return send_rich(token, target, job["rich_html"], photo)
        except Exception as e:
            print(f"rich message failed: {e}", flush=True)
    sent = api(token, "sendMessage",
               {**target, "text": plain_text(job["text"])})
    if photo:
        try:
            reply = {"message_id": sent["message_id"]}
            api_upload(token, "sendPhoto",
                       {**chat, "reply_parameters": reply}, "photo", photo)
        except Exception as e:
            print(f"photo failed: {e}", flush=True)
    return sent


def process_outbox(token):
    for path in sorted(glob.glob(os.path.join(OUTBOX, "*.json"))):
        job_id = os.path.basename(path).removesuffix(".json")
        if not ID_RE.match(job_id):
            continue
        try:
            with open(path, encoding="utf-8") as f:
                job = json.load(f)
            # Removed first so that a job never runs twice.
            os.remove(path)
        except FileNotFoundError:
            continue  # Musemaid gave up on it.
        try:
            result = run_job(token, job)
            mid = result["message_id"] if isinstance(result, dict) else None
            answer = {"ok": True, "message_id": mid}
        except Exception as e:
            answer = {"ok": False, "error": str(e)[:500]}
        print(f"job {job_id} {job.get('kind')}: {answer}", flush=True)
        write(os.path.join(OUTBOX, f"{job_id}.ack.json"), json.dumps(answer))


def write(path, text):
    with open(path + ".tmp", "w", encoding="utf-8") as f:
        f.write(text)
    os.rename(path + ".tmp", path)


def upload_for_inline(token, path):
    """File id of a picture; inline results cannot upload any."""
    sent = api_upload(token, "sendPhoto", {"chat_id": OWNER_ID}, "photo", path)
    api(token, "deleteMessage",
        {"chat_id": OWNER_ID, "message_id": sent["message_id"]})
    return sent["photo"][-1]["file_id"]


def inline_results(token, query):
    request_id = query["query"].strip()
    if query["from"]["id"] != OWNER_ID or not ID_RE.match(request_id):
        return []
    try:
        with open(os.path.join(SUM_DIR, f"{request_id}.rich.html"),
                  encoding="utf-8") as f:
            html = f.read()
    except FileNotFoundError:
        return []
    photo = os.path.join(SUM_DIR, f"{request_id}.jpg")
    file_id = None
    if os.path.exists(photo):
        try:
            file_id = upload_for_inline(token, photo)
        except Exception as e:
            print(f"photo upload failed: {e}", flush=True)
    return [{
        "type": "article",
        "id": request_id,
        "title": "群组总结",
        "description": "发送折叠版总结",
        "input_message_content": {"rich_message": rich_message(html, file_id)},
    }]


def answer(token, query):
    results = inline_results(token, query)
    print(f"inline query from {query['from']['id']}: {len(results)} results",
          flush=True)
    api(token, "answerInlineQuery", {
        "inline_query_id": query["id"], "results": results,
        "cache_time": 0, "is_personal": True,
    })


def main():
    with open(os.path.join(SUM_DIR, "bot_token"), encoding="utf-8") as f:
        token = f.read().strip()
    me = api(token, "getMe")
    write(os.path.join(SUM_DIR, "bot_username"), me["username"])
    print(f"sum inline bot @{me['username']} up", flush=True)
    offset = None
    while True:
        try:
            process_outbox(token)
            # Short long-poll so outbox jobs stay responsive.
            payload = {"timeout": 5, "allowed_updates": ["inline_query"]}
            if offset is not None:
                payload["offset"] = offset
            updates = api(token, "getUpdates", payload, timeout=15)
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
