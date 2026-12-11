/* Offline Rose TSS request construction. This program has no transport. */
#define _POSIX_C_SOURCE 200809L
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <libtatsu/tss.h>

/* Open once, check the descriptor, and read at most one byte past the declared
   file size. Pipes and devices cannot stall a supposedly file-based replay. */
static plist_t read_dict(const char *path, int require_binary)
{
    struct stat status;
    int fd = open(path, O_RDONLY | O_NONBLOCK);
    if (fd < 0)
        return NULL;
    if (fstat(fd, &status) != 0 || !S_ISREG(status.st_mode) ||
        status.st_size <= 0 || status.st_size > 1024 * 1024) {
        close(fd);
        return NULL;
    }
    FILE *stream = fdopen(fd, "rb");
    if (!stream) {
        close(fd);
        return NULL;
    }
    size_t size = (size_t)status.st_size;
    char *bytes = malloc(size + 1);
    plist_t dict = NULL;
    if (bytes && fread(bytes, 1, size + 1, stream) == size && !ferror(stream) &&
        (!require_binary || (size >= 8 && !memcmp(bytes, "bplist00", 8)))) {
        if (plist_from_memory(bytes, (uint32_t)size, &dict, NULL) != PLIST_ERR_SUCCESS ||
            !PLIST_IS_DICT(dict)) {
            plist_free(dict);
            dict = NULL;
        }
    }
    free(bytes);
    fclose(stream);
    return dict;
}

static uint64_t data_size(plist_t value)
{
    uint64_t size = 0;
    if (PLIST_IS_DATA(value))
        plist_get_data_ptr(value, &size);
    return size;
}

static int measured_rose_manifest(plist_t components)
{
    static const char *names[] = {"Rap,RTKitOS", "Rap,SoftwareBinaryDsp1", "Rap,RTKitIOConfig"};
    static const char *flags[] = {"ESEC", "EPRO", "Trusted"};
    if (!components || plist_dict_get_size(components) != sizeof(names) / sizeof(*names))
        return 0;
    for (size_t i = 0; i < sizeof(names) / sizeof(*names); i++) {
        plist_t entry = plist_dict_get_item(components, names[i]);
        if (!PLIST_IS_DICT(entry) || data_size(plist_dict_get_item(entry, "Digest")) != 48)
            return 0;
        size_t count = 1;
        for (size_t j = 0; j < sizeof(flags) / sizeof(*flags); j++) {
            plist_t flag = plist_dict_get_item(entry, flags[j]);
            if (flag) {
                if (!PLIST_IS_BOOLEAN(flag))
                    return 0;
                count++;
            }
        }
        if (plist_dict_get_size(entry) != count)
            return 0;
    }
    return 1;
}

static int add_device_parameters(plist_t parameters, plist_t device)
{
    /* These are the fields copied by libtatsu's Rose builder. The frontend
       maps a dynamic IM4M's 32-byte nonce hash to Rap,Nonce; a manual plist
       must supply Rap,Nonce explicitly. Component data comes only from the
       separately checked manifest, never from this dictionary. */
    static const struct {
        const char *key;
        plist_type type;
        int required;
    } fields[] = {
        {"Rap,BoardID", PLIST_INT, 0}, {"Rap,ChipID", PLIST_INT, 0},
        {"Rap,ECID", PLIST_INT, 1}, {"Rap,Nonce", PLIST_DATA, 1},
        {"Rap,ProductionMode", PLIST_BOOLEAN, 0}, {"Rap,SecurityDomain", PLIST_INT, 0},
        {"Rap,SecurityMode", PLIST_BOOLEAN, 0}, {"Rap,SocLiveNonce", PLIST_BOOLEAN, 0},
        {"Rap,FdrRootCaDigest", PLIST_DATA, 0},
    };
    if (!device)
        return 0;
    for (size_t i = 0; i < sizeof(fields) / sizeof(*fields); i++) {
        plist_t value = plist_dict_get_item(device, fields[i].key);
        if (!value && !fields[i].required)
            continue;
        if (!value || plist_get_node_type(value) != fields[i].type ||
            (fields[i].type == PLIST_INT && plist_int_val_is_negative(value)) ||
            (fields[i].type == PLIST_DATA && !data_size(value)))
            return 0;
        if (fields[i].type == PLIST_INT && fields[i].required && !plist_uint_val_compare(value, 0))
            return 0;
        plist_t copy = plist_copy(value);
        if (!copy)
            return 0;
        plist_dict_set_item(parameters, fields[i].key, copy);
    }
    return 1;
}

int main(int argc, char **argv)
{
    const int device_mode = argc == 4 && !strcmp(argv[1], "--device-request");
    if (!device_mode && (argc < 2 || argc > 3 || !strcmp(argv[1], "--device-request"))) {
        fprintf(stderr, "usage: %s apple-identity.plist [measured-components.plist]\n"
                        "       %s --device-request measured-components.plist rap-parameters.plist\n",
                        argv[0], argv[0]);
        return 2;
    }
    int result = 1;
    plist_t identity = NULL, components = NULL, device = NULL;
    plist_t parameters = plist_new_dict(), request = tss_request_new(NULL), manifest = NULL;
    if (!parameters || !request)
        goto done;
    if (argc == 2 && !strcmp(argv[1], "--check-runtime")) {
        result = 0;
        goto done;
    }
    if (device_mode) {
        /* Private request bytes go to the coordinating process's pipe. Do
           not display a device's challenge on a terminal or create a file. */
        struct stat output;
        if (fstat(STDOUT_FILENO, &output) != 0 || !S_ISFIFO(output.st_mode)) {
            fputs("device request output requires a pipe\n", stderr);
            goto done;
        }
        components = read_dict(argv[2], 0);
        /* The caller losslessly range-checks user integers and writes a canonical
           binary plist. libplist alone saturates oversized XML integers. */
        device = read_dict(argv[3], 1);
        if (!measured_rose_manifest(components) || !add_device_parameters(parameters, device)) {
            fputs("invalid Rose components or device parameters\n", stderr);
            goto done;
        }
        manifest = components;
    } else {
        identity = read_dict(argv[1], 0);
        if (!identity || !PLIST_IS_DICT(plist_dict_get_item(identity, "Manifest")))
            goto done;
        int generic = tss_parameters_add_from_manifest(parameters, identity, true);
        fprintf(stderr, "Generic iOS build-identity import: %d\n", generic);
        /* Accessory build identities need not have the iOS restore ApChipID. */
        plist_free(parameters);
        parameters = plist_new_dict();
        if (!parameters)
            goto done;
        if (argc == 3)
            components = read_dict(argv[2], 0);
        manifest = argc == 3 ? components : plist_dict_get_item(identity, "Manifest");
    }
    if (!manifest || !(manifest = plist_copy(manifest)))
        goto done;
    plist_dict_set_item(parameters, "Manifest", manifest);
    if (tss_request_add_rose_tags(request, parameters, NULL) < 0)
        goto done;
    /* libtatsu before b4294b5 omits this optional boolean. */
    const char *live_nonce = "Rap,SocLiveNonce";
    if (plist_dict_get_item(parameters, live_nonce) && !plist_dict_get_item(request, live_nonce) &&
        plist_dict_copy_bool(request, parameters, live_nonce, NULL) != PLIST_ERR_SUCCESS)
        goto done;
    char *xml = NULL;
    uint32_t length = 0;
    if (plist_to_xml(request, &xml, &length) == PLIST_ERR_SUCCESS) {
        result = fwrite(xml, 1, length, stdout) == length && !fflush(stdout) ? 0 : 1;
        plist_mem_free(xml);
    }
done:
    plist_free(identity);
    plist_free(components);
    plist_free(device);
    plist_free(parameters);
    plist_free(request);
    return result;
}
