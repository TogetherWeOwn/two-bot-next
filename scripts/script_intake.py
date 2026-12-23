import json
import math
import re
import urllib.request

METRICS_BODY_BYTES = 128 * 1024

_JSON_TOKEN = re.compile(r'"(?:[^"\\]|\\.)*(?:"|\\?\Z)|[\[\]{}]', re.DOTALL)


def json_depth_exceeds(text, limit):
    depth = 0
    for match in _JSON_TOKEN.finditer(text):
        token = match.group()
        if token in "[{":
            depth += 1
            if depth > limit:
                return True
        elif token in "]}":
            depth -= 1
    return False


def unique_object(pairs, *, error=ValueError, message="duplicate JSON object key"):
    result = {}
    for key, value in pairs:
        if key in result:
            raise error(message(key) if callable(message) else message)
        result[key] = value
    return result


def _reject_constant(_value):
    raise ValueError("non-finite JSON number")


def _finite_float(text):
    value = float(text)
    if not math.isfinite(value):
        raise ValueError("non-finite JSON number")
    return value


def decode_legacy_json(raw, *, max_depth=None, **options):
    if max_depth is not None:
        # Match json.loads' byte encoding detection, including UTF-16/32 BOMs.
        if isinstance(raw, (bytes, bytearray)):
            raw = raw.decode(json.detect_encoding(raw), "surrogatepass")
        if isinstance(raw, str) and json_depth_exceeds(raw, max_depth):
            raise RecursionError("JSON nesting exceeds the decoder bound")
    return json.loads(raw, **options)


def decode_json(raw, *, max_depth=64):
    if max_depth is None:
        raise ValueError("missing JSON nesting limit")
    return decode_legacy_json(raw, max_depth=max_depth, object_pairs_hook=unique_object,
                              parse_constant=_reject_constant, parse_float=_finite_float)


def read_with_overflow(stream, byte_limit):
    if byte_limit < 0:
        raise ValueError("negative input byte limit")
    return stream.read(byte_limit + 1)


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, request, response, code, message, headers, new_url):
        return None


class _EarlyRefusal(_NoRedirect):
    def __init__(self, error):
        self._error = error

    def http_error_302(self, request, response, code, message, headers):
        response.close()
        raise self._error()

    http_error_301 = http_error_303 = http_error_307 = http_error_308 = http_error_302


def no_redirect_opener(*, https_handler=None, use_proxy=True, redirect_error=None):
    handlers = [] if https_handler is None else [https_handler]
    if not use_proxy:
        handlers.append(urllib.request.ProxyHandler({}))
    handlers.append(_NoRedirect() if redirect_error is None else _EarlyRefusal(redirect_error))
    return urllib.request.build_opener(*handlers)
