# SPDX-FileCopyrightText: 2026 mimicverse.ai
# SPDX-License-Identifier: GPL-3.0-only

"""Project the public commands authorized by the release Profiles."""


VELOCITY_FIELDS = {"forward_mm_per_s", "lateral_mm_per_s", "yaw_mrad_per_s"}


def direct_motion_actions(profile):
    actions = profile["motion_actions"]
    selected = {action["contract_id"]: action["version"] for action in actions}
    if not selected or len(selected) != len(actions):
        raise ValueError("The release requires distinct motion actions")
    return direct_motion_commands(selected, profile["skill"]["task_methods"])


def direct_motion_commands(selected, methods):
    covered = {}
    for method in methods:
        identifier = method["contract_id"]
        steps = method["steps"]
        if method.get("locomotion_session"):
            raise ValueError(f"Grouped motion methods cannot be published: {identifier}")
        if identifier not in selected and not any(step["entry_id"] in selected for step in steps):
            continue
        if (len(steps) != 1 or steps[0]["entry_id"] != identifier
                or steps[0].get("previous_result") is not None or method.get("decision") is not None
                or selected.get(identifier) != method["version"] or identifier in covered):
            raise ValueError(f"Motion action must use one direct method and matching Entry: {identifier}")
        authority = method.get("manual_authorization_ms")
        if authority is not None and (type(authority) is not int or authority <= 0):
            raise ValueError(f"Motion action has invalid manual authority: {identifier}")
        targets = steps[0].get("allowed_targets")
        if not isinstance(targets, list) or not targets:
            raise ValueError(f"Motion action requires approved targets: {identifier}")
        if len(targets) == 1 and targets[0] is True:
            command = {"kind": "transition" if authority is None else "manual_transition"}
        elif all(isinstance(target, dict) and target.keys() == VELOCITY_FIELDS
                 and all(type(value) is int and -(2**31) <= value < 2**31 for value in target.values())
                 for target in targets):
            if authority is not None and len(targets) != 1:
                raise ValueError(f"Manual Walk requires one approved initial target: {identifier}")
            command = ({"kind": "walk", "targets": targets} if authority is None
                       else {"kind": "manual_walk", "target": targets[0]})
        else:
            raise ValueError(f"Motion action requires velocity targets or a single true target: {identifier}")
        covered[identifier] = (method["version"], command)
    if covered.keys() != selected.keys():
        raise ValueError("A selected motion action lacks its direct Skill method")
    return covered
