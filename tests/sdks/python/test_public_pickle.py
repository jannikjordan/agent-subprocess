"""Public exceptions must cross process boundaries and copies unchanged."""

import copy
import pickle
import unittest

import agent_subprocess
from agent_subprocess import (
    RunSettingError,
    SessionError,
    SessionFailure,
    WorkspaceTrustError,
    WorkspaceTrustReport,
    WorkspaceTrustResult,
)
from agent_subprocess._trust import WorkspaceTrustState

SECRET = "failure message that must stay out of the text"
STATE = WorkspaceTrustState("trusted", "trusted", "/repo")
# Written with protocol 4 by the release that rebuilt through the constructor.
OLD_RUN_SETTING_PICKLE = (
    b'\x80\x04\x95x\x00\x00\x00\x00\x00\x00\x00\x8c\x18agent_subpr'
    b'ocess._models\x94\x8c\x0fRunSetti'
    b'ngError\x94\x93\x94(\x8c\x13unsupported'
    b'_setting\x94\x8c\x0eNot available'
    b'.\x94\x8c\x07version\x94\x8c\x05codex\x94\x8c\x07Up'
    b'date.\x94t\x94R\x94.'
)


def samples():
    """One instance with full data per public exception."""
    report = WorkspaceTrustReport(
        "/repo/app", "/home/profile", "changed", STATE, STATE, preview_token="v1:" + "0" * 64,
    )
    return {
        "SessionError": SessionError(SessionFailure("denied", SECRET, "policy", "Bash", "Ask.")),
        "WorkspaceTrustError": WorkspaceTrustError(WorkspaceTrustResult(
            "operation-1", "codex", "failed", "unknown", "stopped", report,
            "denied", "policy", SECRET, "/repo",
        )),
        "RunSettingError": RunSettingError("unsupported_setting", "Not available.", "version", "codex", "Update."),
    }


def app_subclasses(error):
    """App subclasses that keep the constructor of their base."""
    base = type(error)

    def set_slot(self, argument, *rest):
        base.__init__(self, argument, *rest)
        self.origin = argument

    for name, bases, body in (
        ("Plain", (base,), {}),
        ("Second", (base, PermissionError), {}),
        ("Slotted", (base,), {"__slots__": ("origin",), "__init__": set_slot}),
    ):
        cls = type(f"{name}{base.__name__}", bases, body)
        globals()[cls.__name__] = cls  # pickle finds classes by module attribute
        yield cls(*constructor_arguments(error))


def constructor_arguments(error):
    if isinstance(error, RunSettingError):
        return error.code, error.message, error.reason, error.tool, error.remedy
    return (error.failure if isinstance(error, SessionError) else error.result,)


def rebuilds():
    for protocol in range(pickle.HIGHEST_PROTOCOL + 1):
        yield f"pickle {protocol}", lambda value, protocol=protocol: pickle.loads(pickle.dumps(value, protocol))
    yield "copy", copy.copy
    yield "deepcopy", copy.deepcopy


class PublicExceptionPickleTest(unittest.TestCase):
    def test_every_public_exception_has_a_sample(self):
        public = {
            name for name in agent_subprocess.__all__
            if isinstance(value := getattr(agent_subprocess, name), type) and issubclass(value, BaseException)
        }
        self.assertEqual(set(samples()), public)

    def test_exceptions_survive_pickle_and_copy(self):
        errors = list(samples().values())
        errors += [subclass for error in samples().values() for subclass in app_subclasses(error)]
        for error in errors:
            # RunSettingError rebuilds from its constructor arguments only.
            if not isinstance(error, RunSettingError):
                error.context = "added by the app"
                error.add_note("noted by the app")
            for way, rebuild in rebuilds():
                with self.subTest(name=type(error).__name__, way=way):
                    restored = rebuild(error)
                    self.assertIs(type(restored), type(error))
                    self.assertEqual(restored.args, error.args)
                    self.assertEqual(str(restored), str(error))
                    self.assertEqual(repr(restored), repr(error))
                    self.assertEqual(vars(restored), vars(error))
                    self.assertEqual(getattr(restored, "origin", None), getattr(error, "origin", None))
                    self.assertNotIn(SECRET, str(restored) + repr(restored))

    def test_older_run_setting_pickles_still_load(self):
        restored = pickle.loads(OLD_RUN_SETTING_PICKLE)
        expected = samples()["RunSettingError"]
        self.assertEqual((type(restored), restored.args, vars(restored)), (RunSettingError, expected.args, vars(expected)))


if __name__ == "__main__":
    unittest.main()
