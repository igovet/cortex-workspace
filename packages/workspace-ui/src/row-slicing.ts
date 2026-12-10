let slicing = true;
/** Whether rows of a long feed are built in time slices (the default). A test environment with no layout, where every slice is instant, builds them at once. */
export const slicingRows = () => slicing;
export const sliceRows = (on: boolean) => { slicing = on; };
