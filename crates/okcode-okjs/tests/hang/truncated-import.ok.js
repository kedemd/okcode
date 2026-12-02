import pipelineCreatePanel from '../parts/pipeline-creat;

export default {
    tag: 'create-pipeline-modal',

    dependencies: [pipelineCreatePanel],

    attr: {
        modal: {},
        type: {},
        env: {},
        onD,

    context(scope) {
        return {
            get typeName() {
                return String(scope.$attr.type || '').trim();
            },

            get envName() {
                return String(scope.$attr.env || '').trim() || 'default';
            },

            async onCr