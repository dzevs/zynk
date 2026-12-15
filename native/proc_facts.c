#include <errno.h>
#include <stdint.h>
#include <sys/proc.h>
#include <sys/sysctl.h>

struct zynk_m0_proc_snapshot {
    uint64_t birth;
    uint32_t pid;
    uint32_t parent;
    uint32_t uid;
    int32_t status;
};

int zynk_m0_sysctl_snapshot(int pid, struct zynk_m0_proc_snapshot *out) {
    if (pid <= 0 || out == NULL) {
        errno = EINVAL;
        return -1;
    }
    struct kinfo_proc info = {0};
    size_t size = sizeof(info);
    int mib[] = {CTL_KERN, KERN_PROC, KERN_PROC_PID, pid};
    if (sysctl(mib, 4, &info, &size, NULL, 0) != 0) return -1;
    if (size != sizeof(info) || info.kp_proc.p_pid != pid ||
        (info.kp_eproc.e_ucred.cr_uid != 0 &&
         info.kp_eproc.e_ucred.cr_uid != info.kp_eproc.e_pcred.p_ruid) ||
        info.kp_eproc.e_ppid <= 0 || info.kp_proc.p_stat == SZOMB ||
        info.kp_proc.p_starttime.tv_sec <= 0 ||
        (uint64_t)info.kp_proc.p_starttime.tv_sec > (UINT64_MAX - 999999) / 1000000 ||
        info.kp_proc.p_starttime.tv_usec < 0 || info.kp_proc.p_starttime.tv_usec >= 1000000) {
        errno = ESRCH;
        return -1;
    }
    *out = (struct zynk_m0_proc_snapshot){
        .birth = (uint64_t)info.kp_proc.p_starttime.tv_sec * 1000000 + (uint64_t)info.kp_proc.p_starttime.tv_usec,
        .pid = (uint32_t)info.kp_proc.p_pid,
        .parent = (uint32_t)info.kp_eproc.e_ppid,
        .uid = info.kp_eproc.e_ucred.cr_uid,
        .status = info.kp_proc.p_stat,
    };
    return 0;
}
