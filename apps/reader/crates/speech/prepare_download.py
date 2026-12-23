#!/usr/bin/env python3
"""Prepare a static Piper voice download with bounded decoder memory."""
import argparse
import hashlib
import json
from pathlib import Path
import runpy
import shutil
import tarfile
import tempfile


def digest(path):
    with Path(path).open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def main():
    import onnx
    import onnxruntime as ort

    here = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--id", required=True)
    parser.add_argument("--source", type=Path, required=True, help="Pinned model, config, MODEL_CARD and source.json directory")
    parser.add_argument("--espeak-data", type=Path, required=True)
    parser.add_argument("--espeak-source", type=Path, required=True, help="Exact source archive used to build the pronunciation data")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    spec = next(item for item in json.loads((here / "data/voices.json").read_text()) if item["id"] == args.id)
    tools = json.loads((here / "native-source.json").read_text())["operator_tools"]
    if onnx.__version__ != tools["onnx"] or ort.__version__ != tools["onnxruntime"]:
        raise RuntimeError(f"Use onnx=={tools['onnx']} and onnxruntime=={tools['onnxruntime']}")
    source = json.loads((args.source / "source.json").read_text())
    for name, info in source["files"].items():
        if digest(args.source / name) != info["sha256"]:
            raise RuntimeError(f"Source checksum mismatch: {name}")
    model_name = Path(spec["model_file"]).with_suffix(".onnx").name
    config_name = model_name + ".json"
    config = json.loads((args.source / config_name).read_text())
    if config["num_speakers"] != 1 or config["espeak"]["voice"] != spec["phonemizer"]:
        raise RuntimeError("The model configuration does not match the catalogue")
    if spec.get("noise_scale", 0.667) != config["inference"]["noise_scale"] or spec.get("noise_scale_w", 0.8) != config["inference"]["noise_w"]:
        raise RuntimeError("The speech settings do not match the model configuration")
    dependency = next(item for item in json.loads((here / "source-dependencies.json").read_text())["dependencies"] if item["name"] == "espeak_ng")
    if digest(args.espeak_source) != dependency["sha256"]:
        raise RuntimeError("The eSpeak source archive does not match the pinned build source")
    model = onnx.load(args.source / model_name)
    weights = [(tensor.name, tensor.SerializeToString()) for tensor in model.graph.initializer]
    onnx.helper.set_model_props(model, {
        "model_type": "vits", "comment": "piper", "language": spec["language"],
        "voice": spec["phonemizer"], "version": "1", "has_espeak": "1", "has_g2pw": "0",
        "n_speakers": "1", "sample_rate": str(config["audio"]["sample_rate"]),
    })
    transformation = runpy.run_path(str(here / "alba_decoder.py"))["window_decoder"](model)
    if weights != [(tensor.name, tensor.SerializeToString()) for tensor in model.graph.initializer[:len(weights)]]:
        raise RuntimeError("The decoder transformation changed model weights")
    args.output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.output) as temporary:
        work = Path(temporary)
        stage = work / args.id
        stage.mkdir()
        original = work / "optimized.onnx"
        onnx.save(model, original)
        options = ort.SessionOptions()
        options.intra_op_num_threads = 2
        options.inter_op_num_threads = 1
        options.enable_cpu_mem_arena = False
        options.optimized_model_filepath = str(stage / spec["model_file"])
        options.add_session_config_entry("session.save_model_format", "ORT")
        options.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL
        session = ort.InferenceSession(str(original), options, providers=["CPUExecutionProvider"], disabled_optimizers=["NchwcTransformer"])
        del session
        shutil.copy2(args.source / config_name, stage / config_name)
        shutil.copy2(args.source / "MODEL_CARD", stage / "MODEL_CARD")
        shutil.copy2(args.source / "source.json", stage / "source.json")
        license_file = spec.get("license_file", "CC-BY-4.0.txt")
        shutil.copy2(here / "licenses" / license_file, stage / license_file)
        shutil.copytree(args.espeak_data, stage / "espeak-ng-data")
        data = stage / "espeak-ng-data"
        for path in data.glob("*_dict"):
            if path.name not in ("en_dict", f"{spec['phonemizer'].split('-')[0]}_dict"):
                path.unlink()
        for path in (data / "lang").rglob("*"):
            if path.is_file() and path.name not in ("en", spec["phonemizer"]) and not path.name.startswith("en-"):
                path.unlink()
        # Piper and Sherpa use one Unicode code point per phoneme; compound labels are unused.
        (stage / "tokens.txt").write_text("".join(f"{key} {ids[0]}\n" for key, ids in config["phoneme_id_map"].items() if len(key) == 1 and key != "\n"))
        (stage / "VOICE-LICENSE.txt").write_text(f"{spec['attribution']}\n{spec['source_url']}\n{spec['license']}: {spec['license_url']}\n{spec['changes']}\n")
        (stage / "README.txt").write_text(
            f"{spec['name']} - Bokheim voice package\n\n"
            "Load the ORT model with Sherpa-ONNX, tokens.txt and espeak-ng-data.\n"
            f"Required ONNX Runtime: {spec['ort_version']} or later, with compatible operators.\n"
            "See VOICE-LICENSE.txt and the adjacent license files.\n"
            "Matching eSpeak source and model preparation scripts are attached to the same GitHub release.\n"
            "Runtime libraries are supplied by the app. No runtime executable is included here.\n")
        receipt = {
            "source": source, "decoder": transformation, "weights_unchanged": True,
            "model_sha256": digest(stage / spec["model_file"]), "espeak_source": dependency,
            "tools": tools, "transform_sha256": digest(here / "alba_decoder.py"),
            "data_files": {str(path.relative_to(data)): digest(path) for path in sorted(data.rglob("*")) if path.is_file()},
        }
        (stage / "preparation.json").write_text(json.dumps(receipt, indent=2, ensure_ascii=False) + "\n")
        # License texts come from the exact eSpeak source archive.
        import zipfile
        with zipfile.ZipFile(args.espeak_source) as archive:
            for name in ("COPYING", "COPYING.APACHE", "COPYING.BSD2", "COPYING.UCD"):
                source_name = next(path for path in archive.namelist() if path.count("/") == 1 and path.endswith("/" + name))
                (stage / ("espeak-" + name)).write_bytes(archive.read(source_name))
        (stage / "SHA256SUMS").write_text("".join(f"{digest(path)}  {path.relative_to(stage)}\n" for path in sorted(stage.rglob("*")) if path.is_file()))
        output = args.output / (Path(spec["model_file"]).stem + "-bokheim.tar.gz")
        # Fixed tar metadata and gzip timestamp make repeated preparation reproducible.
        import gzip
        with output.open("wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed, tarfile.open(fileobj=compressed, mode="w") as archive:
            for path in sorted(stage.rglob("*")):
                if path.is_file():
                    info = archive.gettarinfo(path, arcname=str(Path(args.id) / path.relative_to(stage)))
                    info.mtime = 0
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    info.mode = 0o644
                    with path.open("rb") as file:
                        archive.addfile(info, file)
        print(json.dumps({"file": str(output), "bytes": output.stat().st_size, "sha256": digest(output)}, indent=2))


if __name__ == "__main__":
    main()
