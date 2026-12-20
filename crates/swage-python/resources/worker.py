import builtins as _builtins
import json
import os
import socket
import sys
import traceback
import types


_SOCKET_ENV = "SWAGE_PYTHON_WORKER_SOCKET"
_ORIGINAL_IMPORT = _builtins.__import__
_STDLIB_MODULE_NAMES = set(getattr(sys, "stdlib_module_names", ()))
_STDLIB_MODULE_NAMES.update(sys.builtin_module_names)
_CALL_COUNTER = 0


def _send(connection, payload):
    line = json.dumps(payload, ensure_ascii=False) + "\n"
    connection.sendall(line.encode("utf-8", errors="backslashreplace"))


def _recv(reader):
    line = reader.readline()
    if not line:
        raise RuntimeError("worker connection closed")
    return json.loads(line.decode("utf-8"))


def _next_call_id():
    global _CALL_COUNTER
    _CALL_COUNTER += 1
    return f"call_{_CALL_COUNTER}"


class ToolError(Exception):
    def __init__(self, tool_name, message, result=None):
        super().__init__(f"{tool_name}: {message}")
        self.tool_name = tool_name
        self.message = message
        self.result = result


def _dispatch_tool(connection, reader, request_id, tool_name, arguments):
    call_id = _next_call_id()
    _send(
        connection,
        {
            "type": "dispatch_tool",
            "request_id": request_id,
            "call_id": call_id,
            "tool_name": tool_name,
            "arguments": arguments,
        },
    )

    while True:
        message = _recv(reader)
        if message["type"] != "dispatch_tool_result":
            raise RuntimeError(f"unexpected host message: {message['type']}")
        if message["request_id"] != request_id or message["call_id"] != call_id:
            raise RuntimeError("dispatch_tool_result correlation mismatch")
        if message.get("error"):
            error = message["error"]
            raise ToolError(tool_name, error["message"], error.get("result"))
        return message.get("result")


def _make_python_execute_module(connection, reader, request_id):
    module = types.ModuleType("swage")
    module.ToolError = ToolError
    def shell(command, timeout_secs=None):
        arguments = {"command": command}
        if timeout_secs is not None:
            arguments["timeout_secs"] = timeout_secs
        return _dispatch_tool(connection, reader, request_id, "shell", arguments)

    module.shell = shell

    def call(tool, **arguments):
        return _dispatch_tool(
            connection, reader, request_id, tool,
            {key: value for key, value in arguments.items() if value is not None},
        )

    module.read_file = lambda path, *, start_line=None, line_count=None, offset_bytes=None, max_output_bytes=None, justification=None: call(
        "file_read", justification=justification, path=path, start_line=start_line, line_count=line_count, offset_bytes=offset_bytes,
        max_output_bytes=max_output_bytes
    )
    module.write_file = lambda path, content, *, append=None, justification=None: call(
        "file_write", justification=justification, path=path, content=content, append=append
    )
    module.edit_files = lambda changes, *, justification=None: call("file_edit", justification=justification, changes=changes)
    module.list_files = lambda path=".", *, glob=None, offset_bytes=None, max_output_bytes=None, timeout_secs=None, justification=None: call(
        "file_list", justification=justification, path=path, glob=glob, offset_bytes=offset_bytes,
        max_output_bytes=max_output_bytes, timeout_secs=timeout_secs
    )
    module.search_files = lambda pattern, path=".", *, glob=None, case_sensitive=None, files_only=None, offset_bytes=None, max_output_bytes=None, timeout_secs=None, justification=None: call(
        "file_search", justification=justification, pattern=pattern, path=path, glob=glob,
        case_sensitive=case_sensitive, files_only=files_only, offset_bytes=offset_bytes,
        max_output_bytes=max_output_bytes, timeout_secs=timeout_secs
    )
    module.web_search = lambda query, *, max_results=None, page=None, max_output_bytes=None, timeout_secs=None, offset_bytes=None: call(
        "web_search", query=query, max_results=max_results, page=page,
        max_output_bytes=max_output_bytes, timeout_secs=timeout_secs, offset_bytes=offset_bytes
    )
    module.fetch_url = lambda url, *, offset_bytes=None, max_output_bytes=None, timeout_secs=None: call(
        "url_fetch", url=url, offset_bytes=offset_bytes,
        max_output_bytes=max_output_bytes, timeout_secs=timeout_secs
    )
    return module


def _program_builtins(allowed_imports):
    def _safe_import(name, globals=None, locals=None, fromlist=(), level=0):
        if level != 0:
            raise ImportError("relative imports are not allowed")

        top_level_name = name.split(".", 1)[0]
        if top_level_name in allowed_imports:
            return allowed_imports[top_level_name]
        if top_level_name in _STDLIB_MODULE_NAMES:
            return _ORIGINAL_IMPORT(name, globals, locals, fromlist, level)
        raise ImportError(f"import of '{name}' is not allowed")

    return {**vars(_builtins), "__import__": _safe_import}


def _execute_python(request_id, connection, reader, payload):
    module = _make_python_execute_module(connection, reader, request_id)
    previous_working_directory = os.getcwd()

    globals_dict = {
        "__builtins__": _program_builtins({"swage": module}),
        "__name__": "__main__",
        "swage": module,
    }

    try:
        # Run user code relative to the requested tool context directory so
        # imports and file access behave like the host-side invocation.
        os.chdir(payload["working_directory"])
        exec(compile(payload["code"], "<python_execute>", "exec"), globals_dict, globals_dict)
        return None, None
    except BaseException as error:
        return error.__class__.__name__, traceback.format_exc()
    finally:
        os.chdir(previous_working_directory)


def main():
    socket_path = os.environ.get(_SOCKET_ENV)
    if not socket_path:
        raise RuntimeError(f"{_SOCKET_ENV} is not set")

    connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    connection.connect(socket_path)
    reader = connection.makefile("rb")

    # Only the interpreter writes to the second connection. The launcher
    # keeps its own stdout, so its diagnostics cannot enter the printout.
    # Configure the original stream before dup2 changes its seekability.
    sys.stdout.reconfigure(encoding="utf-8", write_through=True)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as output:
        output.connect(socket_path)
        os.dup2(output.fileno(), sys.stdout.fileno())
    _send(connection, {"type": "ready"})

    message = _recv(reader)
    if message["type"] == "shutdown":
        _send(connection, {"type": "shutdown_ack"})
        return
    if message["type"] != "execute":
        raise RuntimeError(f"expected execute message, got {message['type']}")

    request_id = message["request_id"]
    payload = message["payload"]

    if payload["kind"] != "python_execute":
        raise RuntimeError(f"unknown execute payload kind: {payload['kind']}")
    exception_type, traceback_text = _execute_python(
        request_id, connection, reader, payload
    )

    _send(
        connection,
        {
            "type": "execution_result",
            "request_id": request_id,
            "exception_type": exception_type,
            "traceback": traceback_text,
        },
    )

    try:
        message = _recv(reader)
        if message["type"] == "shutdown":
            _send(connection, {"type": "shutdown_ack"})
    except Exception:
        pass


if __name__ == "__main__":
    try:
        main()
    except BaseException as error:
        socket_path = os.environ.get(_SOCKET_ENV)
        if socket_path:
            try:
                connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                connection.connect(socket_path)
                _send(
                    connection,
                    {
                        "type": "error",
                        "message": traceback.format_exc()
                        or f"{error.__class__.__name__}: {error}",
                    },
                )
            except Exception:
                pass
        sys.exit(1)
