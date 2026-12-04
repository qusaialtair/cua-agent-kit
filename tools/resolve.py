"""Portable runtime discovery helpers for cua-agent-kit tools and eval scripts."""

from __future__ import annotations

import os
import shutil
from pathlib import Path

DEFAULT_VLM_SUBPATHS: dict[str, tuple[str, str]] = {
    "ui-tars": (
        "UI-TARS-1.5-7B-GGUF/UI-TARS-1.5-7B.Q4_K_M.gguf",
        "UI-TARS-1.5-7B-GGUF/UI-TARS-1.5-7B.mmproj-Q8_0.gguf",
    ),
    "holo": (
        "Holo1.5-3B-GGUF/Holo1.5-3B.Q4_K_M.gguf",
        "Holo1.5-3B-GGUF/Holo1.5-3B.mmproj-Q8_0.gguf",
    ),
}


def _machine_config() -> dict:
    """Machine-local path overrides, read from ~/.cua-agent-kit.json (git-ignored,
    per-machine). Shape: {"driver": "...", "llama_server": "...", "agent_browser": "...",
    "browser_node_root": "...", "vlm_root": "...", "cua_s1_src": "...", "checkpoint": "..."}.
    Resolution order everywhere stays: explicit flag > env var > this config > PATH/standard dirs."""
    import json

    for cand in (Path.home() / ".cua-agent-kit.json",):
        try:
            if cand.is_file():
                data = json.loads(cand.read_text(encoding="utf-8"))
                return data if isinstance(data, dict) else {}
        except Exception:
            return {}
    return {}


def _config_path(key: str) -> Path | None:
    value = _machine_config().get(key)
    if not value:
        return None
    path = Path(str(value))
    return path if path.exists() else None


def _first_existing(candidates: list[Path]) -> Path | None:
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def resolve_driver(explicit: str | None = None) -> str:
    """Resolve the cua-driver executable from explicit path, env, PATH, or standard dirs."""
    if explicit:
        path = Path(explicit)
        if path.is_file():
            return str(path)
        raise FileNotFoundError(f"cua-driver executable not found: {explicit}")

    env_path = os.environ.get("CUA_DRIVER")
    if env_path:
        path = Path(env_path)
        if path.is_file():
            return str(path)
        raise FileNotFoundError(f"CUA_DRIVER points to missing file: {env_path}")

    cfg = _config_path("driver")
    if cfg is not None:
        return str(cfg)

    for name in ("cua-driver", "cua-driver.exe"):
        found = shutil.which(name)
        if found:
            return found

    candidates: list[Path] = []
    if os.name == "nt":
        local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
        candidates.extend(
            [
                local_app_data / "Programs" / "Cua" / "cua-driver" / "bin" / "cua-driver.exe",
                local_app_data / "Programs" / "trycua" / "cua-driver-rs" / "bin" / "cua-driver.exe",
            ]
        )
    else:
        candidates.extend(
            [
                Path.home() / ".cua-driver" / "bin" / "cua-driver",
                Path.home() / ".local" / "bin" / "cua-driver",
                Path("/usr/local/bin/cua-driver"),
            ]
        )

    hit = _first_existing(candidates)
    if hit is not None:
        return str(hit)
    raise FileNotFoundError("cua-driver executable not found; pass --driver or set CUA_DRIVER")


def _wrap_agent_browser_path(path: Path) -> list[str]:
    if path.suffix.lower() == ".js":
        node = shutil.which("node") or "node"
        return [node, str(path)]
    return [str(path)]


def resolve_agent_browser_cmd(explicit: str | None = None, node_root: str | None = None) -> list[str]:
    """Resolve the agent-browser invocation (standalone binary or Node CLI script)."""
    if explicit:
        path = Path(explicit)
        if path.is_file():
            return _wrap_agent_browser_path(path)
        raise FileNotFoundError(f"agent-browser path not found: {explicit}")

    env_path = os.environ.get("CUA_AGENT_BROWSER") or _machine_config().get("agent_browser")
    if env_path:
        path = Path(env_path)
        if path.is_file():
            return _wrap_agent_browser_path(path)
        raise FileNotFoundError(f"CUA_AGENT_BROWSER points to missing file: {env_path}")

    if node_root:
        cli = Path(node_root) / "node_modules" / "agent-browser" / "bin" / "agent-browser.js"
        if cli.is_file():
            return _wrap_agent_browser_path(cli)
        raise FileNotFoundError(f"agent-browser CLI script not found under node_root: {cli}")

    for name in ("agent-browser", "agent-browser.exe"):
        found = shutil.which(name)
        if found:
            return [found]

    candidates: list[Path] = []
    if os.name == "nt":
        local_app_data = Path(os.environ.get("LOCALAPPDATA") or (Path.home() / "AppData" / "Local"))
        candidates.append(local_app_data / "Programs" / "agent-browser" / "agent-browser.exe")
    else:
        candidates.extend(
            [
                Path.home() / ".local" / "bin" / "agent-browser",
                Path("/usr/local/bin/agent-browser"),
            ]
        )

    hit = _first_existing(candidates)
    if hit is not None:
        return [str(hit)]

    env_root = os.environ.get("CUA_BROWSER_NODE_ROOT") or _machine_config().get("browser_node_root")
    if env_root:
        cli = Path(env_root) / "node_modules" / "agent-browser" / "bin" / "agent-browser.js"
        if cli.is_file():
            return _wrap_agent_browser_path(cli)
        raise FileNotFoundError(f"agent-browser CLI script not found under CUA_BROWSER_NODE_ROOT: {cli}")

    raise FileNotFoundError(
        "agent-browser not found; install standalone binary or npm package, or pass --agent-browser / --node-root"
    )


def resolve_llama_server(explicit: str | None = None) -> str:
    """Resolve the llama-server executable from explicit path, LLAMA_SERVER, or PATH."""
    if explicit:
        path = Path(explicit)
        if path.is_file():
            return str(path)
        raise FileNotFoundError(f"llama-server executable not found: {explicit}")

    env_path = os.environ.get("LLAMA_SERVER")
    if env_path:
        path = Path(env_path)
        if path.is_file():
            return str(path)
        raise FileNotFoundError(f"LLAMA_SERVER points to missing file: {env_path}")

    cfg = _config_path("llama_server")
    if cfg is not None:
        return str(cfg)

    for name in ("llama-server", "llama-server.exe"):
        found = shutil.which(name)
        if found:
            return found

    raise FileNotFoundError(
        "llama-server executable not found; pass --llama-server, set LLAMA_SERVER, or add llama_server to ~/.cua-agent-kit.json"
    )


def resolve_vlm_files(
    model_key: str,
    model_path: str | None = None,
    mmproj_path: str | None = None,
    models_dir: str | None = None,
) -> tuple[str, str]:
    """Resolve GGUF model and mmproj paths from explicit args or CUA_MODELS_DIR."""
    if model_path or mmproj_path:
        if not (model_path and mmproj_path):
            raise ValueError("pass both --model-path and --mmproj-path when overriding model files")
        m_file = Path(model_path)
        p_file = Path(mmproj_path)
        if not m_file.is_file():
            raise FileNotFoundError(f"VLM model file not found: {model_path}")
        if not p_file.is_file():
            raise FileNotFoundError(f"VLM mmproj file not found: {mmproj_path}")
        return str(m_file), str(p_file)

    if model_key not in DEFAULT_VLM_SUBPATHS:
        supported = ", ".join(sorted(DEFAULT_VLM_SUBPATHS))
        raise ValueError(f"unknown model key {model_key!r}; supported: {supported}")

    cfg_root = _machine_config().get("vlm_root")
    base = models_dir or os.environ.get("CUA_MODELS_DIR") or cfg_root
    if not base:
        raise FileNotFoundError(
            "VLM model directory not configured; pass --models-dir, set CUA_MODELS_DIR, or pass --model-path and --mmproj-path"
        )
    rel_model, rel_mmproj = DEFAULT_VLM_SUBPATHS[model_key]
    m_file = Path(base) / rel_model
    p_file = Path(base) / rel_mmproj
    if not m_file.is_file():
        raise FileNotFoundError(f"VLM model file not found: {m_file}")
    if not p_file.is_file():
        raise FileNotFoundError(f"VLM mmproj file not found: {p_file}")
    return str(m_file), str(p_file)


def resolve_cua_s1(
    cua_s1_src: str | None = None,
    checkpoint: str | None = None,
) -> tuple[str | None, str]:
    """Resolve optional cua_s1 source tree and required cua-s1-forms checkpoint path."""
    src_raw = cua_s1_src or os.environ.get("CUA_S1_SRC") or _machine_config().get("cua_s1_src")
    resolved_src: str | None = None
    if src_raw:
        src_path = Path(src_raw)
        if not src_path.exists():
            raise FileNotFoundError(f"cua_s1 source directory not found: {src_raw}")
        resolved_src = str(src_path.resolve())

    ckpt_raw = checkpoint or os.environ.get("CUA_S1_CHECKPOINT") or _machine_config().get("checkpoint")
    if not ckpt_raw:
        models_dir = os.environ.get("CUA_MODELS_DIR")
        if models_dir:
            ckpt_raw = str(Path(models_dir) / "cua-s1-forms" / "cua-s1-forms.safetensors")

    if not ckpt_raw:
        raise FileNotFoundError(
            "cua-s1 checkpoint not configured; pass --checkpoint or set CUA_S1_CHECKPOINT / CUA_MODELS_DIR"
        )
    ckpt_path = Path(ckpt_raw)
    if not ckpt_path.is_file():
        raise FileNotFoundError(f"cua-s1 checkpoint not found: {ckpt_path}")
    return resolved_src, str(ckpt_path)
