/* Exercise the installed libtatsu against public package metadata only. */
#include <stdio.h>
#include <libtatsu/tss.h>

int main(int argc, char **argv)
{
    if (argc != 2 && argc != 3) {
        fprintf(stderr, "usage: %s apple-identity.plist [measured-components.plist]\n", argv[0]);
        return 2;
    }
    int result = 1;
    plist_t identity = NULL, components = NULL;
    plist_t parameters = plist_new_dict(), request = tss_request_new(NULL);
    if (!parameters || !request ||
        plist_read_from_file(argv[1], &identity, NULL) != PLIST_ERR_SUCCESS)
        goto done;
    plist_t manifest = plist_dict_get_item(identity, "Manifest");
    if (!PLIST_IS_DICT(manifest))
        goto done;
    const int generic = tss_parameters_add_from_manifest(parameters, identity, true);
    fprintf(stderr, "Generic iOS build-identity import: %d\n", generic);
    /* Rose's component builder takes a Manifest dictionary directly. An
       accessory build need not supply the iOS restore helper's ApChipID. */
    plist_free(parameters);
    parameters = plist_new_dict();
    if (!parameters)
        goto done;
    plist_dict_set_item(parameters, "Manifest", plist_copy(manifest));
    if (argc == 3) {
        if (plist_read_from_file(argv[2], &components, NULL) != PLIST_ERR_SUCCESS ||
            !PLIST_IS_DICT(components))
            goto done;
        plist_dict_set_item(parameters, "Manifest", plist_copy(components));
    }
    if (tss_request_add_rose_tags(request, parameters, NULL) < 0)
        goto done;
    /* Serialize to stdout for assertions. No network client is called. */
    char *xml = NULL;
    uint32_t length = 0;
    if (plist_to_xml(request, &xml, &length) == PLIST_ERR_SUCCESS) {
        result = fwrite(xml, 1, length, stdout) == length ? 0 : 1;
        plist_mem_free(xml);
    }
done:
    plist_free(identity);
    plist_free(components);
    plist_free(parameters);
    plist_free(request);
    return result;
}
