#!/usr/bin/env python3
"""Measure the CUDA core, including startup. Stop mozart.service before starting this probe."""
import csv
import os
import subprocess
import sys
import time
from pathlib import Path


def inactive_since():
    unit = subprocess.check_output(['systemctl', 'show', '-p', 'ActiveState', '-p', 'InactiveEnterTimestampMonotonic',
                                    'mozart.service'], text=True).splitlines()
    state = dict(line.split('=', 1) for line in unit)
    if state['ActiveState'] != 'inactive':
        raise RuntimeError(f'mozart.service: {state}')
    return state['InactiveEnterTimestampMonotonic']


def main(prefix, args):
    stopped = inactive_since()
    with open(prefix + '.csv', 'x', buffering=1) as f, open(prefix + '.log', 'x') as log:
        samples = csv.writer(f)
        samples.writerow(['monotonic_s', 'rss_kib', 'hwm_kib', 'mem_available_kib'])
        cmd = [sys.executable, str(Path(__file__).with_name('moss_cuda_pipeline.py')), *args]
        child = subprocess.Popen(cmd, stdout=log, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic()
            while True:
                pid, status_code, usage = os.wait4(child.pid, os.WNOHANG)
                if pid:
                    child.returncode = os.waitstatus_to_exitcode(status_code)
                    break
                status = Path(f'/proc/{child.pid}/status').read_text().splitlines()
                rss = {k: int(line.split()[1]) for line in status for k in ('VmRSS:', 'VmHWM:') if line.startswith(k)}
                if rss:
                    mem = int(Path('/proc/meminfo').read_text().split('MemAvailable:')[1].split()[0])
                    samples.writerow([time.monotonic(), rss['VmRSS:'], rss['VmHWM:'], mem])
                deadline += 0.5
                time.sleep(max(0, deadline - time.monotonic()))
        finally:
            if child.poll() is None:
                child.terminate()
            child.wait()
        if child.returncode:
            raise subprocess.CalledProcessError(child.returncode, cmd)
    if stopped != inactive_since():
        raise RuntimeError('mozart.service restarted during test')
    print('peak HWM (KiB):', usage.ru_maxrss)


if __name__ == '__main__':
    if len(sys.argv) < 3:
        sys.exit('usage: sample_rss.py OUTPUT_PREFIX PIPELINE_ARGS...')
    main(sys.argv[1], sys.argv[2:])
