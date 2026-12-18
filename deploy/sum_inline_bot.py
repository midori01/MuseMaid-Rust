#!/usr/bin/env python3
"""Handler for @midori_sum_bot (Muse VM only).

Two jobs:
1. Inline queries (owner-triggered -sum): query text is a sum
   request id; answer with the RichMessage from
   data/sum/<id>.rich.html so the owner account can post the
   collapsible summary without Premium. Only the owner's
   queries are answered with content.
2. Bot outbox (public -sum in allowlisted groups): the daemon
   writes data/sum/bot_outbox/<id>.json jobs; this handler
   executes them via Bot API so the summary is posted by the
   bot itself, then writes <id>.ack.json. The bot must be a
   member of the target group (privacy mode is irrelevant:
   it never needs to read group messages, the userbot sees
   the -sum trigger and fetches history).

Stdlib only; Bot API via HTTPS_PROXY env.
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


def api(token, method, payload=None, timeout=40):
    req = urllib.request.Request(
        f"https://api.telegram.org/bot{token}/{method}",
        data=json.dumps(payload or {}).encode(),
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        try:
            body = json.load(e)
        except Exception:
            raise
        raise RuntimeError(f"{method}: {body.get('description', e)}") from None


def api_photo(token, chat_id, path):
    boundary = uuid.uuid4().hex
    with open(path, "rb") as f:
        data = f.read()
    parts = []
    parts.append(
        f"--{boundary}\r\nContent-Disposition: form-data; "
        f'name="chat_id"\r\n\r\n{chat_id}\r\n'.encode()
    )
    parts.append(
        f"--{boundary}\r\nContent-Disposition: form-data; "
        f'name="photo"; filename="brief.jpg"\r\n'
        f"Content-Type: image/jpeg\r\n\r\n".encode() + data + b"\r\n"
    )
    parts.append(f"--{boundary}--\r\n".encode())
    req = urllib.request.Request(
        f"https://api.telegram.org/bot{token}/sendPhoto",
        data=b"".join(parts),
        headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
    )
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        try:
            body = json.load(e)
        except Exception:
            raise
        raise RuntimeError(f"sendPhoto: {body.get('description', e)}") from None


def api_multipart(token, method, fields, files):
    """Bot API multipart call: fields {name: str}, files
    {name: (filename, bytes, content_type)} for attach:// refs."""
    boundary = uuid.uuid4().hex
    parts = []
    for name, value in fields.items():
        parts.append(
            f"--{boundary}\r\nContent-Disposition: form-data; "
            f'name="{name}"\r\n\r\n{value}\r\n'.encode()
        )
    for name, (filename, data, ctype) in files.items():
        parts.append(
            f"--{boundary}\r\nContent-Disposition: form-data; "
            f'name="{name}"; filename="{filename}"\r\n'
            f"Content-Type: {ctype}\r\n\r\n".encode() + data + b"\r\n"
        )
    parts.append(f"--{boundary}--\r\n".encode())
    req = urllib.request.Request(
        f"https://api.telegram.org/bot{token}/{method}",
        data=b"".join(parts),
        headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
    )
    try:
        with urllib.request.urlopen(req, timeout=60) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        try:
            body = json.load(e)
        except Exception:
            raise
        raise RuntimeError(f"{method}: {body.get('description', e)}") from None


def rich_payload(html, photo_path=None, file_id=None):
    """InputRichMessage with the brief image embedded; html must
    reference tg://photo?id=brief."""
    payload = {"html": html}
    if photo_path or file_id:
        payload["media"] = [{
            "id": "brief",
            "media": {"type": "photo",
                      "media": "attach://brief" if photo_path else file_id},
        }]
    return payload


def plain_fallback(markdown):
    """Summary markdown -> readable plain text (rich failed)."""
    out = []
    for line in (markdown or "").splitlines():
        line = line.replace("**>", "").replace("**", "")
        if line.startswith(">"):
            line = line[1:].lstrip()
        out.append(line.rstrip("|").rstrip())
    return "\n".join(out).strip()[:4000]


def send_message(token, payload, method="sendMessage"):
    """Send with reply degradation.

    The trigger message was seen by the userbot, not by this bot
    (privacy mode), so Telegram may reject the reply target with
    "message to be replied not found". allow_sending_without_reply
    covers that; if it still fails that way, retry once with no
    reply at all rather than dropping the message.
    """
    try:
        return api(token, method, payload)
    except RuntimeError as e:
        if "message to be replied not found" not in str(e):
            raise
        if "reply_parameters" not in payload:
            raise
        print("bot reply target not found; resending without reply",
              flush=True)
        payload = {k: v for k, v in payload.items()
                   if k != "reply_parameters"}
        return api(token, method, payload)


def run_job(token, job):
    kind = job.get("kind")
    chat_id = job.get("chat_id")
    if not isinstance(chat_id, int) or chat_id >= 0:
        raise ValueError(f"bad chat_id {chat_id!r}")
    reply = job.get("reply_to_message_id")
    reply_params = {"reply_parameters": {
        "message_id": reply,
        "allow_sending_without_reply": True,
    }} if reply else {}
    if kind == "send_text":
        r = send_message(token, {
            "chat_id": chat_id, "text": job["text"][:4000], **reply_params})
    elif kind == "send_rich":
        photo_path = job.get("photo_path")
        if photo_path:
            photo_path = os.path.realpath(photo_path)
            if not photo_path.startswith(os.path.realpath(SUM_DIR) + os.sep):
                raise ValueError("photo_path outside sum dir")
        try:
            # Rich messages go through sendRichMessage (Bot API
            # 10.1+); sendMessage has no rich_message parameter
            # and rejects the call as empty text. The brief image
            # rides inside the same message via a tg://photo
            # media binding (attach:// upload), not a separate
            # sendPhoto.
            if photo_path:
                with open(photo_path, "rb") as f:
                    data = f.read()
                fields = {
                    "chat_id": str(chat_id),
                    "rich_message": json.dumps(
                        rich_payload(job["rich_html"], photo_path)),
                }
                if reply_params:
                    fields["reply_parameters"] = json.dumps(
                        reply_params["reply_parameters"])
                try:
                    r = api_multipart(token, "sendRichMessage", fields,
                                      {"brief": ("brief.jpg", data,
                                                 "image/jpeg")})
                except RuntimeError as e:
                    if "message to be replied not found" not in str(e) \
                            or "reply_parameters" not in fields:
                        raise
                    fields.pop("reply_parameters")
                    r = api_multipart(token, "sendRichMessage", fields,
                                      {"brief": ("brief.jpg", data,
                                                 "image/jpeg")})
            else:
                r = send_message(token, {
                    "chat_id": chat_id,
                    "rich_message": {"html": job["rich_html"]},
                    **reply_params}, method="sendRichMessage")
        except Exception as e:
            print(f"bot send_rich failed ({e}); plain fallback", flush=True)
            r = send_message(token, {
                "chat_id": chat_id,
                "text": plain_fallback(job.get("text")),
                **reply_params})
            if photo_path:
                # Rich failed: keep the image, as a reply to the
                # plain summary rather than a detached message.
                mid = (r.get("result") or {}).get("message_id")
                try:
                    api_photo(token, chat_id, photo_path)
                except Exception as e2:
                    print(f"bot fallback photo failed ({e2})", flush=True)
    elif kind == "edit_text":
        r = api(token, "editMessageText", {
            "chat_id": chat_id, "message_id": job["message_id"],
            "text": job["text"][:4000]})
    elif kind == "delete":
        r = api(token, "deleteMessage", {
            "chat_id": chat_id, "message_id": job["message_id"]})
    elif kind == "send_photo":
        path = os.path.realpath(job["photo_path"])
        if not path.startswith(os.path.realpath(SUM_DIR) + os.sep):
            raise ValueError("photo_path outside sum dir")
        r = api_photo(token, chat_id, path)
    else:
        raise ValueError(f"unknown job kind {kind!r}")
    result = r.get("result")
    return result.get("message_id") if isinstance(result, dict) else None


def process_outbox(token):
    for path in sorted(glob.glob(os.path.join(OUTBOX, "*.json"))):
        name = os.path.basename(path)
        if name.endswith(".ack.json") or name.endswith(".tmp"):
            continue
        job_id = name[:-5]
        if not ID_RE.match(job_id):
            continue
        claimed = path + ".processing"
        try:
            os.rename(path, claimed)
        except OSError:
            continue
        ack = {"ok": False, "error": "unknown"}
        try:
            with open(claimed, encoding="utf-8") as f:
                job = json.load(f)
            mid = run_job(token, job)
            ack = {"ok": True, "message_id": mid}
            print(f"bot job {job_id} {job.get('kind')} -> {mid}", flush=True)
        except Exception as e:
            ack = {"ok": False, "error": str(e)[:500]}
            print(f"bot job {job_id} failed: {e}", flush=True)
        finally:
            try:
                os.remove(claimed)
            except OSError:
                pass
            tmp = os.path.join(OUTBOX, f"{job_id}.ack.json.tmp")
            with open(tmp, "w", encoding="utf-8") as f:
                json.dump(ack, f)
            os.rename(tmp, os.path.join(OUTBOX, f"{job_id}.ack.json"))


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
            # Embed the brief image in the same rich message.
            # Inline results cannot carry attach:// uploads, so
            # upload once via sendPhoto to the owner, delete that
            # copy immediately, and bind the resulting file_id.
            file_id = None
            jpg = os.path.join(SUM_DIR, f"{text}.jpg")
            if os.path.exists(jpg):
                try:
                    sent = api_photo(token, OWNER_ID, jpg)["result"]
                    file_id = sent["photo"][-1]["file_id"]
                    api(token, "deleteMessage", {
                        "chat_id": OWNER_ID,
                        "message_id": sent["message_id"]})
                except Exception as e:
                    print(f"inline brief upload failed ({e})", flush=True)
                    file_id = None
            results = [{
                "type": "article",
                "id": text,
                "title": "群组总结",
                "description": "发送折叠版总结",
                "input_message_content": {
                    "rich_message": rich_payload(rich_html, file_id=file_id)},
            }]
            print(f"answered inline {text} len={len(rich_html)} "
                  f"photo={bool(file_id)}", flush=True)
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
            process_outbox(token)
            # Short long-poll so outbox jobs stay responsive.
            payload = {"timeout": 5, "allowed_updates": ["inline_query"]}
            if offset is not None:
                payload["offset"] = offset
            updates = api(token, "getUpdates", payload, timeout=15).get("result", [])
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
