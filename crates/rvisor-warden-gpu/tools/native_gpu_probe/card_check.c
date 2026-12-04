// A guest fixture for native_gpu_scrub_worker.sh clean (issue 2306): verifies either that
// a CPU sandbox has no NVIDIA device nodes and cannot initialize CUDA (`no-gpu`), or that
// a GPU sandbox sees exactly one card and prints its UUID and model (`gpu`). Not a benchmark.
//
//   card_check no-gpu
//   card_check gpu
#define _GNU_SOURCE
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef int CUresult;
typedef int CUdevice;
typedef struct {
    unsigned char bytes[16];
} CUuuid;

static int fail(const char *what, int rc) {
    fprintf(stderr, "card_check: %s rc=%d\n", what, rc);
    return 3;
}

static int check_no_gpu(void) {
    DIR *dir = opendir("/dev");
    if (!dir) {
        return fail("opendir(/dev)", errno);
    }
    struct dirent *ent;
    int found = 0;
    while ((ent = readdir(dir)) != NULL) {
        if (strncmp(ent->d_name, "nvidia", 6) == 0) {
            fprintf(stderr, "card_check: unexpected /dev/%s\n", ent->d_name);
            found++;
        }
    }
    closedir(dir);
    if (found != 0) {
        return fail("unexpected_nvidia_dev_nodes", found);
    }

    void *lib = dlopen("libcuda.so.1", RTLD_NOW);
    if (!lib) {
        fprintf(stderr, "card_check: dlopen(libcuda.so.1): %s\n", dlerror());
        return 3;
    }
    CUresult (*cu_init)(unsigned int) =
        (CUresult (*)(unsigned int))dlsym(lib, "cuInit");
    if (!cu_init) {
        fprintf(stderr, "card_check: dlsym(cuInit): %s\n", dlerror());
        dlclose(lib);
        return 3;
    }
    CUresult rc = cu_init(0);
    dlclose(lib);
    if (rc == 0) {
        return fail("cuInit_succeeded_without_gpu", rc);
    }
    printf("NO_GPU ok dev_nvidia=0 cuInit=%d\n", rc);
    fflush(stdout);
    return 0;
}

static int check_gpu(void) {
    void *lib = dlopen("libcuda.so.1", RTLD_NOW);
    if (!lib) {
        fprintf(stderr, "card_check: dlopen(libcuda.so.1): %s\n", dlerror());
        return 3;
    }
    CUresult (*cu_init)(unsigned int) =
        (CUresult (*)(unsigned int))dlsym(lib, "cuInit");
    CUresult (*cu_count)(int *) =
        (CUresult (*)(int *))dlsym(lib, "cuDeviceGetCount");
    CUresult (*cu_get)(CUdevice *, int) =
        (CUresult (*)(CUdevice *, int))dlsym(lib, "cuDeviceGet");
    CUresult (*cu_name)(char *, int, CUdevice) =
        (CUresult (*)(char *, int, CUdevice))dlsym(lib, "cuDeviceGetName");
    CUresult (*cu_uuid)(CUuuid *, CUdevice) =
        (CUresult (*)(CUuuid *, CUdevice))dlsym(lib, "cuDeviceGetUuid_v2");
    if (!cu_uuid) {
        cu_uuid = (CUresult (*)(CUuuid *, CUdevice))dlsym(lib, "cuDeviceGetUuid");
    }
    if (!cu_init || !cu_count || !cu_get || !cu_name || !cu_uuid) {
        fprintf(stderr, "card_check: missing libcuda.so.1 symbol\n");
        dlclose(lib);
        return 3;
    }

    CUresult rc = cu_init(0);
    if (rc != 0) {
        dlclose(lib);
        return fail("cuInit", rc);
    }
    int count = 0;
    rc = cu_count(&count);
    if (rc != 0) {
        dlclose(lib);
        return fail("cuDeviceGetCount", rc);
    }
    if (count != 1) {
        dlclose(lib);
        return fail("expected_one_gpu", count);
    }
    CUdevice dev = 0;
    rc = cu_get(&dev, 0);
    if (rc != 0) {
        dlclose(lib);
        return fail("cuDeviceGet", rc);
    }
    char name[256];
    memset(name, 0, sizeof(name));
    rc = cu_name(name, (int)sizeof(name), dev);
    if (rc != 0 || name[0] == '\0') {
        dlclose(lib);
        return fail("cuDeviceGetName", rc);
    }
    name[sizeof(name) - 1] = '\0';
    CUuuid uuid;
    memset(&uuid, 0, sizeof(uuid));
    rc = cu_uuid(&uuid, dev);
    if (rc != 0) {
        dlclose(lib);
        return fail("cuDeviceGetUuid", rc);
    }
    dlclose(lib);

    printf("GPU count=%d uuid=GPU-%02x%02x%02x%02x-%02x%02x-%02x%02x-%02x%02x-%02x%02x%02x%02x%02x%02x model=%s\n",
           count,
           uuid.bytes[0], uuid.bytes[1], uuid.bytes[2], uuid.bytes[3],
           uuid.bytes[4], uuid.bytes[5],
           uuid.bytes[6], uuid.bytes[7],
           uuid.bytes[8], uuid.bytes[9],
           uuid.bytes[10], uuid.bytes[11], uuid.bytes[12], uuid.bytes[13], uuid.bytes[14], uuid.bytes[15],
           name);
    fflush(stdout);
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 2) {
        fprintf(stderr, "usage: card_check no-gpu|gpu\n");
        return 2;
    }
    if (strcmp(argv[1], "no-gpu") == 0) {
        return check_no_gpu();
    }
    if (strcmp(argv[1], "gpu") == 0) {
        return check_gpu();
    }
    fprintf(stderr, "usage: card_check no-gpu|gpu\n");
    return 2;
}
