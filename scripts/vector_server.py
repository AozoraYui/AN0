#!/usr/bin/env python3
"""
AI-Plugin local vector service.

This service keeps all embeddings and ChromaDB data on the local machine.
Node talks to it over 127.0.0.1 only.
"""

import gc
import hmac
import json
import os
import queue
import shutil
import signal
import sys
import threading
import time
import traceback
import faulthandler
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

try:
    import fcntl
except ImportError:
    fcntl = None

# huggingface_hub reads HF_ENDPOINT during import in some versions, so set it
# before importing sentence-transformers/chromadb.
if "HF_ENDPOINT" not in os.environ:
    os.environ["HF_ENDPOINT"] = os.environ.get("AI_PLUGIN_HF_ENDPOINT", "https://hf-mirror.com")

import chromadb
from sentence_transformers import SentenceTransformer


CHROMA_DB_PATH = sys.argv[1] if len(sys.argv) > 1 else "./chroma_db"
SERVER_HOST = sys.argv[2] if len(sys.argv) > 2 else "127.0.0.1"
SERVER_PORT = int(sys.argv[3]) if len(sys.argv) > 3 else 9901
SERVER_VERSION = "2026-12-11.2"
AUTO_RECOVER_CORRUPTED = os.environ.get("AI_PLUGIN_VECTOR_AUTO_RECOVER", "1").strip().lower() not in ("0", "false", "no", "off")
MAX_CORRUPT_BACKUPS = 2
try:
    LOCK_WAIT_SECONDS = max(0.0, float(os.environ.get("AI_PLUGIN_VECTOR_LOCK_WAIT_SECONDS", "15")))
except ValueError:
    LOCK_WAIT_SECONDS = 15.0
try:
    SHUTDOWN_FLUSH_TIMEOUT_SECONDS = max(1.0, float(os.environ.get("AI_PLUGIN_VECTOR_SHUTDOWN_TIMEOUT_SECONDS", "15")))
except ValueError:
    SHUTDOWN_FLUSH_TIMEOUT_SECONDS = 15.0
AUTH_TOKEN = os.environ.get("AI_PLUGIN_VECTOR_AUTH_TOKEN", "").strip()
MIN_AUTH_TOKEN_LEN = 16
LOOPBACK_HOSTS = {"127.0.0.1", "::1", "localhost"}
MAX_REQUEST_BYTES = 8 * 1024 * 1024
MAX_DOCUMENTS_PER_REQUEST = 64
MAX_TEXT_CHARS = 12000
MODEL_NAME = sys.argv[4] if len(sys.argv) > 4 else os.environ.get(
    "AI_PLUGIN_VECTOR_MODEL",
    "shibing624/text2vec-base-chinese",
)
COLLECTION_NAME = os.environ.get("AI_PLUGIN_VECTOR_COLLECTION", "ai_memory")

embedding_model = None
chroma_client = None
collection = None
is_ready = False
is_shutting_down = False
init_error = ""
init_error_code = ""
init_failed = False
recovered_from_corruption = False
recovery_backup_path = ""
recovery_reason = ""
server_exit_code = 0
last_count = 0
storage_lock_file = None
storage_lock_path = ""
storage_lock_guard = threading.Lock()
embedding_lock = threading.RLock()
collection_lock = threading.RLock()
shutdown_requested = threading.Event()
active_write_cond = threading.Condition()
active_write_requests = 0


class StorageLockError(RuntimeError):
    pass

try:
    sys.stdout.reconfigure(errors="backslashreplace")
    sys.stderr.reconfigure(errors="backslashreplace")
except Exception:
    pass

faulthandler.enable()


def safe_log(message, *, stream=None):
    target = sys.stdout if stream is None else stream
    try:
        print(message, file=target, flush=True)
    except (BrokenPipeError, OSError, ValueError):
        pass


def strip_surrogates(value):
    text = str(value if value is not None else "")
    return "".join(ch for ch in text if not 0xD800 <= ord(ch) <= 0xDFFF)


def sanitize_text(value, trim=False):
    text = strip_surrogates(value).replace("\x00", "")
    return text.strip() if trim else text


def sanitize_json_value(value):
    if value is None or isinstance(value, (int, float, bool)):
        return value
    if isinstance(value, str):
        return sanitize_text(value)
    if isinstance(value, list):
        return [sanitize_json_value(item) for item in value]
    if isinstance(value, tuple):
        return [sanitize_json_value(item) for item in value]
    if isinstance(value, dict):
        clean = {}
        for key, item in value.items():
            clean_key = sanitize_text(key, trim=True)
            if not clean_key:
                continue
            clean[clean_key] = sanitize_json_value(item)
        return clean
    return sanitize_text(value)


def safe_json_dumps(payload):
    return json.dumps(sanitize_json_value(payload), ensure_ascii=False)


def sanitize_metadata(metadata):
    clean = {}
    if not isinstance(metadata, dict):
        return clean
    for key, value in metadata.items():
        if value is None:
            continue
        clean_key = sanitize_text(key, trim=True)
        if not clean_key:
            continue
        if isinstance(value, (str, int, float, bool)):
            clean[clean_key] = sanitize_text(value) if isinstance(value, str) else value
        else:
            clean[clean_key] = safe_json_dumps(value)
    return clean


def read_json(handler):
    length = int(handler.headers.get("Content-Length", "0") or "0")
    if length <= 0:
        return {}
    if length > MAX_REQUEST_BYTES:
        raise ValueError(f"request body exceeds {MAX_REQUEST_BYTES} bytes")
    raw = handler.rfile.read(length)
    return sanitize_json_value(json.loads(raw.decode("utf-8", errors="replace")))


def write_json(handler, status, payload):
    body = safe_json_dumps(payload).encode("utf-8", errors="replace")
    try:
        handler.send_response(status)
        handler.send_header("Content-Type", "application/json; charset=utf-8")
        handler.send_header("Content-Length", str(len(body)))
        handler.end_headers()
        handler.wfile.write(body)
    except (BrokenPipeError, ConnectionResetError):
        if getattr(handler, "path", "") != "/health":
            safe_log("Client disconnected before response could be sent")


def compact_error(exc):
    return sanitize_text(f"{type(exc).__name__}: {exc}")


def coerce_text(value):
    return sanitize_text(value, trim=True)


def encode_texts_resilient(ids, texts):
    try:
        with embedding_lock:
            embeddings = embedding_model.encode(texts, normalize_embeddings=True, show_progress_bar=False)
        if hasattr(embeddings, "tolist"):
            embeddings = embeddings.tolist()
        return embeddings, []
    except Exception as exc:
        safe_log(f"Batch embedding failed, falling back to single-item encode: {compact_error(exc)}")

    embeddings = []
    failures = []
    for index, text in enumerate(texts):
        try:
            embeddings.append(get_embedding(text))
        except Exception as exc:
            failures.append({
                "id": ids[index] if index < len(ids) else "",
                "index": index,
                "error": compact_error(exc),
                "preview": text[:120],
            })
            embeddings.append(None)
    return embeddings, failures


def is_corrupted_chroma_error(exc):
    text = compact_error(exc).lower()
    if not text:
        return False
    direct_markers = (
        "failed to apply logs to the hnsw segment writer",
        "error sending backfill request to compactor",
        "hnsw segment writer",
        "database disk image is malformed",
        "file is not a database",
        "sqlite3.databaseerror",
        "unpicklingerror",
    )
    if any(marker in text for marker in direct_markers):
        return True
    if "hnsw" in text and any(word in text for word in ("corrupt", "failed", "invalid", "malformed", "eof", "cannot open", "deserialize", "segment", "panic")):
        return True
    if "compactor" in text and any(word in text for word in ("backfill", "failed", "corrupt", "panic")):
        return True
    if "segment" in text and any(word in text for word in ("corrupt", "malformed", "panic")):
        return True
    return False


def prune_old_corrupt_backups(parent_dir, base_name, keep=MAX_CORRUPT_BACKUPS):
    prefix = f"{base_name}.corrupt."
    backups = []
    try:
        for entry in os.scandir(parent_dir):
            if not entry.name.startswith(prefix):
                continue
            if entry.is_symlink():
                continue
            try:
                mtime = entry.stat(follow_symlinks=False).st_mtime
            except OSError:
                mtime = 0
            backups.append((mtime, entry.name, entry.path))
    except OSError:
        return
    backups.sort(key=lambda item: (item[0], item[1]), reverse=True)
    for _, _, old_path in backups[max(0, keep):]:
        try:
            shutil.rmtree(old_path, ignore_errors=True)
        except OSError:
            pass


def quarantine_corrupted_chroma_dir(db_path):
    raw = str(db_path or "").strip()
    if not raw:
        raise RuntimeError("empty chroma db path")
    if os.path.islink(raw):
        raise RuntimeError(f"refusing to quarantine symlink path: {raw}")
    target = os.path.abspath(raw)
    if os.path.islink(target):
        raise RuntimeError(f"refusing to quarantine symlink path: {target}")
    parent_dir = os.path.dirname(target)
    base_name = os.path.basename(target)
    home_dir = os.path.abspath(os.path.expanduser("~"))
    if not base_name or base_name in (".", "..") or parent_dir == target or target == home_dir:
        raise RuntimeError(f"refusing to quarantine unsafe path: {target}")

    backup_path = ""
    if os.path.exists(target):
        stamp = datetime.now().strftime("%Y%m%d-%H%M%S")
        candidate = os.path.join(parent_dir, f"{base_name}.corrupt.{stamp}")
        suffix = 1
        while os.path.exists(candidate):
            candidate = os.path.join(parent_dir, f"{base_name}.corrupt.{stamp}-{suffix}")
            suffix += 1
        os.rename(target, candidate)
        backup_path = candidate
        prune_old_corrupt_backups(parent_dir, base_name, MAX_CORRUPT_BACKUPS)
    os.makedirs(target, exist_ok=True)
    return backup_path


def get_storage_lock_path(db_path):
    target = os.path.abspath(str(db_path or "").strip() or "./chroma_db")
    parent_dir = os.path.dirname(target)
    base_name = os.path.basename(target) or "chroma_db"
    return os.path.join(parent_dir, f".{base_name}.lock")


def _unlock_and_close_file(fh):
    if fh is None:
        return
    try:
        if fcntl is not None:
            fcntl.flock(fh.fileno(), fcntl.LOCK_UN)
    except OSError:
        pass
    try:
        fh.close()
    except OSError:
        pass


def acquire_storage_lock(db_path, wait_seconds=LOCK_WAIT_SECONDS):
    global storage_lock_file, storage_lock_path
    if fcntl is None:
        return ""
    with storage_lock_guard:
        if storage_lock_file is not None:
            return storage_lock_path
    lock_path = get_storage_lock_path(db_path)
    parent_dir = os.path.dirname(lock_path)
    if parent_dir:
        os.makedirs(parent_dir, exist_ok=True)
    if os.path.islink(lock_path):
        raise StorageLockError(f"refusing to use symlink lock file: {lock_path}")
    fh = open(lock_path, "a+", encoding="utf-8")
    deadline = time.monotonic() + max(0.0, float(wait_seconds))
    while True:
        if shutdown_requested.is_set() or is_shutting_down:
            fh.close()
            return ""
        try:
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            break
        except BlockingIOError:
            if time.monotonic() >= deadline:
                fh.close()
                raise StorageLockError(f"Another vector_server process holds the ChromaDB lock: {lock_path}")
            time.sleep(0.1)
        except Exception:
            fh.close()
            raise
    with storage_lock_guard:
        if shutdown_requested.is_set() or is_shutting_down:
            _unlock_and_close_file(fh)
            return ""
        try:
            fh.seek(0)
            fh.truncate(0)
            fh.write(f"pid={os.getpid()} port={SERVER_PORT} acquired_at={datetime.now().isoformat()}\n")
            fh.flush()
        except OSError:
            pass
        storage_lock_file = fh
        storage_lock_path = lock_path
    return lock_path


def release_storage_lock():
    global storage_lock_file, storage_lock_path
    with storage_lock_guard:
        fh = storage_lock_file
        storage_lock_file = None
        storage_lock_path = ""
    _unlock_and_close_file(fh)


def release_chroma_client():
    global chroma_client, collection
    with collection_lock:
        client = chroma_client
        collection = None
        chroma_client = None
        if client is not None:
            try:
                system = getattr(client, "_system", None)
                if system is not None and hasattr(system, "stop"):
                    system.stop()
            except Exception:
                pass
            try:
                clear_cache = getattr(client, "clear_system_cache", None)
                if callable(clear_cache):
                    clear_cache()
            except Exception:
                pass
        try:
            from chromadb.api.shared_system_client import SharedSystemClient
            if hasattr(SharedSystemClient, "clear_system_cache"):
                SharedSystemClient.clear_system_cache()
        except Exception:
            pass
    gc.collect()


def wait_for_active_writes(timeout_seconds=SHUTDOWN_FLUSH_TIMEOUT_SECONDS):
    deadline = time.monotonic() + max(0.0, float(timeout_seconds))
    with active_write_cond:
        while active_write_requests > 0:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            active_write_cond.wait(timeout=remaining)
    return True


def graceful_close_chroma():
    global is_ready, is_shutting_down, server_exit_code
    is_shutting_down = True
    is_ready = False
    if not wait_for_active_writes(SHUTDOWN_FLUSH_TIMEOUT_SECONDS):
        safe_log("Timed out waiting for in-flight write requests during shutdown")
    acquired = collection_lock.acquire(timeout=SHUTDOWN_FLUSH_TIMEOUT_SECONDS)
    if not acquired:
        safe_log("Timed out waiting for active ChromaDB write lock during shutdown; skipping unsafe close")
        if server_exit_code == 0:
            server_exit_code = 1
        return
    try:
        had_client = chroma_client is not None or collection is not None
        if had_client:
            release_chroma_client()
            safe_log("Vector database flushed and closed cleanly")
    finally:
        collection_lock.release()


def open_chroma_collection():
    global chroma_client, collection, last_count
    with collection_lock:
        if shutdown_requested.is_set() or is_shutting_down:
            return
        chroma_client = chromadb.PersistentClient(path=CHROMA_DB_PATH)
        collection = chroma_client.get_or_create_collection(name=COLLECTION_NAME)
        last_count = int(collection.count())


def shutdown_after_init_failure(server):
    time.sleep(0.5)
    server.shutdown()


def init_model(server=None):
    global embedding_model, chroma_client, collection, is_ready, init_error, init_error_code
    global init_failed, recovered_from_corruption, recovery_backup_path, recovery_reason, server_exit_code, last_count
    try:
        safe_log(f"HuggingFace endpoint: {os.environ.get('HF_ENDPOINT', '')}")
        safe_log(f"Loading embedding model: {MODEL_NAME}")
        embedding_model = SentenceTransformer(MODEL_NAME)
        test_embedding = get_embedding("AI-Plugin vector self test")
        safe_log(f"Embedding model loaded, dimension={len(test_embedding)}")

        if shutdown_requested.is_set() or is_shutting_down:
            return
        acquire_storage_lock(CHROMA_DB_PATH)
        if shutdown_requested.is_set() or is_shutting_down:
            return

        safe_log(f"Opening ChromaDB: {CHROMA_DB_PATH}")
        try:
            open_chroma_collection()
        except Exception as open_exc:
            if shutdown_requested.is_set() or is_shutting_down:
                return
            if not (AUTO_RECOVER_CORRUPTED and is_corrupted_chroma_error(open_exc)):
                raise
            reason = compact_error(open_exc)
            safe_log(f"Detected corrupted ChromaDB index ({reason}), quarantining and recreating clean index...")
            with collection_lock:
                if shutdown_requested.is_set() or is_shutting_down:
                    return
                release_chroma_client()
                backup_path = quarantine_corrupted_chroma_dir(CHROMA_DB_PATH)
                open_chroma_collection()
                if shutdown_requested.is_set() or is_shutting_down:
                    return
                recovered_from_corruption = True
                recovery_backup_path = backup_path
                recovery_reason = reason
            safe_log(f"Vector database corrupted ({reason}), quarantined to {backup_path} and recreated clean index")

        if shutdown_requested.is_set() or is_shutting_down:
            return
        is_ready = True
        init_error = ""
        init_error_code = ""
        safe_log("Vector database ready")
    except Exception as exc:
        if shutdown_requested.is_set() or is_shutting_down:
            return
        init_failed = True
        init_error = compact_error(exc)
        if isinstance(exc, StorageLockError):
            init_error_code = "storage_locked"
        elif is_corrupted_chroma_error(exc):
            init_error_code = "chroma_corrupted"
        else:
            init_error_code = "init_failed"
        server_exit_code = 1
        safe_log(f"Vector database init failed: {init_error}")
        safe_log(traceback.format_exc())
        if server is not None:
            threading.Thread(target=shutdown_after_init_failure, args=(server,), daemon=True).start()


def reset_collection():
    global collection, last_count
    with collection_lock:
        if is_shutting_down or chroma_client is None:
            raise RuntimeError("service shutting down")
        try:
            chroma_client.delete_collection(name=COLLECTION_NAME)
        except Exception:
            pass
        collection = chroma_client.get_or_create_collection(name=COLLECTION_NAME)
        last_count = int(collection.count())
        return last_count


def get_embedding(text):
    with embedding_lock:
        embedding = embedding_model.encode(coerce_text(text), normalize_embeddings=True, show_progress_bar=False)
    if hasattr(embedding, "tolist"):
        embedding = embedding.tolist()
    if isinstance(embedding, list) and embedding and isinstance(embedding[0], list):
        return embedding[0]
    return embedding


def update_cached_count():
    global last_count
    last_count = int(collection.count())
    return last_count


class VectorDBHandler(BaseHTTPRequestHandler):
    def _is_authorized(self):
        if len(AUTH_TOKEN) < MIN_AUTH_TOKEN_LEN:
            return False
        header = str(self.headers.get("Authorization", "") or "").strip()
        if not header.startswith("Bearer "):
            return False
        provided = header[7:].strip()
        return bool(provided) and hmac.compare_digest(provided, AUTH_TOKEN)

    def _require_auth(self):
        if self._is_authorized():
            return True
        write_json(self, 401, {"success": False, "error": "unauthorized"})
        return False

    def do_GET(self):
        try:
            if not self._require_auth():
                return
            if self.path == "/health":
                self.handle_health()
            elif self.path == "/stats":
                self.handle_stats()
            else:
                write_json(self, 404, {"error": "not found"})
        except Exception as exc:
            self.handle_exception(exc)

    def do_POST(self):
        try:
            if not self._require_auth():
                return
            is_write = self.path in ("/add", "/upsert", "/add_many", "/upsert_many", "/delete", "/delete_where", "/reset")
            if is_write:
                global active_write_requests
                with active_write_cond:
                    if is_shutting_down:
                        write_json(self, 503, {"error": "service shutting down"})
                        return
                    active_write_requests += 1
            try:
                if self.path == "/health":
                    self.handle_health()
                elif self.path in ("/add", "/upsert"):
                    self.handle_add()
                elif self.path in ("/add_many", "/upsert_many"):
                    self.handle_add_many()
                elif self.path == "/search":
                    self.handle_search()
                elif self.path == "/delete":
                    self.handle_delete()
                elif self.path == "/delete_where":
                    self.handle_delete_where()
                elif self.path == "/stats":
                    self.handle_stats()
                elif self.path == "/reset":
                    self.handle_reset()
                else:
                    write_json(self, 404, {"error": "not found"})
            finally:
                if is_write:
                    with active_write_cond:
                        active_write_requests = max(0, active_write_requests - 1)
                        if active_write_requests == 0:
                            active_write_cond.notify_all()
        except ValueError as exc:
            if "request body exceeds" in str(exc):
                write_json(self, 413, {"success": False, "error": str(exc)})
                return
            self.handle_exception(exc)
        except Exception as exc:
            self.handle_exception(exc)

    def handle_exception(self, exc):
        if isinstance(exc, (BrokenPipeError, ConnectionResetError)):
            if getattr(self, "path", "") != "/health":
                safe_log("Client disconnected during request handling")
            return
        error = compact_error(exc)
        safe_log(f"Request failed: {error}")
        safe_log(traceback.format_exc())
        try:
            write_json(self, 500, {"success": False, "error": error})
        except Exception:
            pass

    def handle_health(self):
        write_json(self, 200, {
            "ready": is_ready and not is_shutting_down,
            "shutting_down": is_shutting_down,
            "failed": init_failed,
            "error": init_error,
            "error_code": init_error_code,
            "recovered": recovered_from_corruption,
            "recovery_backup": recovery_backup_path,
            "recovery_reason": recovery_reason,
            "model": MODEL_NAME,
            "collection": COLLECTION_NAME,
            "server_version": SERVER_VERSION,
            "path": CHROMA_DB_PATH,
            "endpoint": os.environ.get("HF_ENDPOINT", ""),
        })

    def handle_stats(self):
        if not self._ensure_ready():
            return
        try:
            busy = not collection_lock.acquire(blocking=False)
            count = last_count
            if not busy:
                try:
                    if is_shutting_down or collection is None:
                        write_json(self, 503, {"success": False, "error": "service shutting down"})
                        return
                    count = update_cached_count()
                finally:
                    collection_lock.release()
            write_json(self, 200, {
                "success": True,
                "ready": True,
                "count": count,
                "busy": busy,
                "cached": busy,
                "model": MODEL_NAME,
                "collection": COLLECTION_NAME,
                "server_version": SERVER_VERSION,
                "path": CHROMA_DB_PATH,
                "recovered": recovered_from_corruption,
                "recovery_backup": recovery_backup_path,
                "recovery_reason": recovery_reason,
            })
        except Exception as exc:
            write_json(self, 500, {"success": False, "error": str(exc)})

    def _ensure_ready(self):
        if is_shutting_down:
            write_json(self, 503, {"error": "service shutting down"})
            return False
        if is_ready:
            return True
        write_json(self, 503, {"error": init_error or "service not ready"})
        return False

    def handle_add(self):
        if not self._ensure_ready():
            return
        data = read_json(self)
        doc_id = coerce_text(data.get("id", ""))
        text = coerce_text(data.get("text", ""))
        if not doc_id or not text:
            write_json(self, 400, {"error": "id and text are required"})
            return
        if len(text) > MAX_TEXT_CHARS:
            write_json(self, 413, {"error": f"text exceeds {MAX_TEXT_CHARS} characters"})
            return
        metadata = sanitize_metadata(data.get("metadata", {}))
        embedding = get_embedding(text)
        with collection_lock:
            if is_shutting_down or collection is None:
                write_json(self, 503, {"error": "service shutting down"})
                return
            collection.upsert(ids=[doc_id], embeddings=[embedding], documents=[text], metadatas=[metadata])
            total_count = last_count
        write_json(self, 200, {"success": True, "count": 1, "total_count": total_count})

    def handle_add_many(self):
        if not self._ensure_ready():
            return
        data = read_json(self)
        docs = data.get("documents", [])
        if not isinstance(docs, list) or len(docs) > MAX_DOCUMENTS_PER_REQUEST:
            write_json(self, 413, {"error": f"documents must contain at most {MAX_DOCUMENTS_PER_REQUEST} items"})
            return
        ids = []
        texts = []
        metadatas = []
        for item in docs:
            if not isinstance(item, dict):
                continue
            doc_id = coerce_text(item.get("id", ""))
            text = coerce_text(item.get("text", ""))
            if not doc_id or not text:
                continue
            if len(text) > MAX_TEXT_CHARS:
                continue
            ids.append(doc_id)
            texts.append(text)
            metadatas.append(sanitize_metadata(item.get("metadata", {})))
        if not ids:
            write_json(self, 200, {"success": True, "count": 0})
            return
        embeddings, failures = encode_texts_resilient(ids, texts)
        ok_ids = []
        ok_texts = []
        ok_metadatas = []
        ok_embeddings = []
        for index, embedding in enumerate(embeddings):
            if embedding is None:
                continue
            ok_ids.append(ids[index])
            ok_texts.append(texts[index])
            ok_metadatas.append(metadatas[index])
            ok_embeddings.append(embedding)
        total_count = last_count
        if ok_ids:
            with collection_lock:
                if is_shutting_down or collection is None:
                    write_json(self, 503, {"error": "service shutting down"})
                    return
                collection.upsert(ids=ok_ids, embeddings=ok_embeddings, documents=ok_texts, metadatas=ok_metadatas)
                total_count = last_count
        if failures:
            safe_log(f"Skipped {len(failures)} embedding document(s): {safe_json_dumps(failures[:5])}")
        write_json(self, 200, {
            "success": len(ok_ids) > 0,
            "count": len(ok_ids),
            "total_count": total_count,
            "failed": len(failures),
            "failures": failures[:5],
        })

    def handle_search(self):
        if not self._ensure_ready():
            return
        data = read_json(self)
        query = coerce_text(data.get("query", ""))
        if len(query) > MAX_TEXT_CHARS:
            write_json(self, 413, {"error": f"query exceeds {MAX_TEXT_CHARS} characters"})
            return
        limit = max(1, min(int(data.get("limit", 10) or 10), 80))
        where = data.get("where")
        if not query:
            write_json(self, 200, {"results": []})
            return
        query_embedding = get_embedding(query)
        kwargs = {
            "query_embeddings": [query_embedding],
            "n_results": limit,
            "include": ["documents", "metadatas", "distances"],
        }
        if isinstance(where, dict) and where:
            kwargs["where"] = sanitize_metadata(where)
        with collection_lock:
            if is_shutting_down or collection is None:
                write_json(self, 503, {"error": "service shutting down"})
                return
            results = collection.query(**kwargs)
        formatted = []
        ids = results.get("ids", [[]])[0] or []
        docs = results.get("documents", [[]])[0] or []
        metas = results.get("metadatas", [[]])[0] or []
        distances = results.get("distances", [[]])[0] or []
        for index, doc_id in enumerate(ids):
            formatted.append({
                "id": doc_id,
                "text": docs[index] if index < len(docs) else "",
                "metadata": metas[index] if index < len(metas) else {},
                "distance": distances[index] if index < len(distances) else 0,
            })
        write_json(self, 200, {"results": formatted})

    def handle_delete(self):
        if not self._ensure_ready():
            return
        data = read_json(self)
        ids = [coerce_text(item) for item in data.get("ids", []) if coerce_text(item)]
        total_count = last_count
        if ids:
            with collection_lock:
                if is_shutting_down or collection is None:
                    write_json(self, 503, {"error": "service shutting down"})
                    return
                collection.delete(ids=ids)
                total_count = last_count
        write_json(self, 200, {"success": True, "count": len(ids), "total_count": total_count})

    def handle_delete_where(self):
        if not self._ensure_ready():
            return
        data = read_json(self)
        where = data.get("where")
        if not isinstance(where, dict) or not where:
            write_json(self, 400, {"error": "where is required"})
            return
        with collection_lock:
            if is_shutting_down or collection is None:
                write_json(self, 503, {"error": "service shutting down"})
                return
            collection.delete(where=sanitize_metadata(where))
            total_count = last_count
        write_json(self, 200, {"success": True, "total_count": total_count})

    def handle_reset(self):
        if not self._ensure_ready():
            return
        try:
            count = reset_collection()
            write_json(self, 200, {"success": True, "count": count})
        except Exception as exc:
            status = 503 if "shutting down" in str(exc).lower() else 500
            write_json(self, status, {"success": False, "error": compact_error(exc)})

    def log_message(self, _format, *args):
        return


class ReusableHTTPServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def handle_error(self, request, client_address):
        safe_log(f"Unhandled request error from {client_address}")
        safe_log(traceback.format_exc())


def main():
    global is_shutting_down, is_ready
    if SERVER_HOST not in LOOPBACK_HOSTS:
        safe_log(f"Refusing to bind vector server to non-loopback host: {SERVER_HOST}", stream=sys.stderr)
        sys.exit(1)
    if len(AUTH_TOKEN) < MIN_AUTH_TOKEN_LEN:
        safe_log("AI_PLUGIN_VECTOR_AUTH_TOKEN must be set (at least 16 chars) before starting vector_server.py", stream=sys.stderr)
        sys.exit(1)
    os.makedirs(CHROMA_DB_PATH, exist_ok=True)
    server = ReusableHTTPServer((SERVER_HOST, SERVER_PORT), VectorDBHandler)
    shutdown_signal_queue = queue.SimpleQueue()

    def shutdown_watcher():
        global is_shutting_down, is_ready
        sig_name = shutdown_signal_queue.get()
        is_shutting_down = True
        is_ready = False
        shutdown_requested.set()
        safe_log(f"Received {sig_name}, shutting down vector server gracefully...")
        server.shutdown()

    threading.Thread(target=shutdown_watcher, daemon=True).start()

    def trigger_graceful_shutdown(signum, _frame=None):
        global is_shutting_down, is_ready
        is_shutting_down = True
        is_ready = False
        sig_name = signal.Signals(signum).name if isinstance(signum, int) else str(signum)
        shutdown_signal_queue.put_nowait(sig_name)

    for sig_name in ("SIGTERM", "SIGINT"):
        sig = getattr(signal, sig_name, None)
        if sig is not None:
            try:
                signal.signal(sig, trigger_graceful_shutdown)
            except (OSError, ValueError):
                pass

    safe_log(f"HTTP server listening at http://{SERVER_HOST}:{SERVER_PORT}, version={SERVER_VERSION}")
    threading.Thread(target=init_model, args=(server,), daemon=True).start()
    try:
        if not is_shutting_down:
            server.serve_forever()
    except KeyboardInterrupt:
        is_shutting_down = True
        is_ready = False
        shutdown_requested.set()
    finally:
        is_shutting_down = True
        is_ready = False
        shutdown_requested.set()
        try:
            server.server_close()
        finally:
            graceful_close_chroma()
            release_storage_lock()
    if init_failed or server_exit_code != 0:
        sys.exit(server_exit_code or 1)


if __name__ == "__main__":
    main()
