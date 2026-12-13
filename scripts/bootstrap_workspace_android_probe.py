"""Compile the complete production projection factory, dispatcher, and models."""
import json
import os
from pathlib import Path
import subprocess

from client_declarations import declaration_block, declaring_file, kotlin_package_closure, suite_root

ROOT = Path(__file__).resolve().parents[1]
SUITE = suite_root(ROOT)
ANDROID = SUITE / "android/app/src/main/java/me/egigoka/pomodorough/data"
# Repository methods the probe class runs as-is on its own state fields.
CLASSIFIERS = ("visibleHistoryCount", "hasLocalSyncState", "hasRemoteSyncState")
# Entry points the probe must compile from production, never from a stand-in.
REQUIRED = ("object SynchronizedProjectionRequestFactory", "class CoreProjectionDispatcher", "data class PendingSyncQueues")


def section(path, start, end):
    source = path.read_text()
    begin = source.index(start)
    return source[begin:source.index(end, begin)]


def android(rows, temporary, bridge):
    compiler = Path(os.environ.get("KOTLINC", "/Applications/Android Studio.app/Contents/plugins/Kotlin/kotlinc/bin/kotlinc"))
    libraries = compiler.parent.parent / "lib"
    gradle = Path.home() / ".gradle/wrapper/dists"
    serialization = [next(gradle.glob(f"**/{name}-1.6.2.jar")) for name in
                     ("kotlinx-serialization-json-jvm", "kotlinx-serialization-core-jvm")]
    classpath = os.pathsep.join(map(str, [*serialization, libraries / "kotlinx-coroutines-core-jvm.jar"]))
    program = probe_program()
    source = temporary / "Probe.kt"
    source.write_text(program)
    jar = temporary / "probe.jar"
    env = dict(os.environ, JAVA_HOME=os.environ.get("JAVA_HOME", "/Applications/Android Studio.app/Contents/jbr/Contents/Home"))
    sources = [source, *production_sources(program)]
    subprocess.run([str(compiler), *map(str, sources), "-cp", classpath, "-Xplugin=" + str(libraries / "kotlinx-serialization-compiler-plugin.jar"),
                    "-include-runtime", "-d", str(jar)], env=env, check=True, capture_output=True)
    result = subprocess.run([str(Path(env["JAVA_HOME"]) / "bin/java"), "-cp", str(jar) + os.pathsep + classpath,
                             "me.egigoka.pomodorough.data.ProbeKt", str(bridge)],
        input="".join(json.dumps(value) + "\n" for _, value in rows), text=True, capture_output=True, check=True)
    return [json.loads(line) for line in result.stdout.splitlines()]


def probe_program():
    """The probe's Kotlin program with the repository's classifier methods inserted unchanged."""
    methods = "\n".join(declaration_block(ANDROID, "fun " + name, "*.kt") for name in CLASSIFIERS)
    return (ROOT / "scripts/bootstrap_workspace_android.kt").read_text().replace("// INSERT_METHODS", methods)


def production_sources(program=None):
    """Every production file of the package that the probe program uses, directly or not."""
    sources = kotlin_package_closure(ANDROID, program or probe_program())
    for required in REQUIRED:
        path = declaring_file(ANDROID, required, "*.kt")
        assert path in sources, f"{path} declares {required!r} but is not compiled"
    return sources
